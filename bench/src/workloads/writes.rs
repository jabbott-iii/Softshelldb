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

//! `random_write` and `bulk_load_sorted`: commits on one thread under the
//! default options, without a sync per commit.
//!
//! `random_write` also reports the share of the write path's CPU time
//! spent on checksums and on memtable inserts, the measures whose
//! thresholds would reopen ADR-0003 and ADR-0016 (above 10% on checksums)
//! and ADR-0009 (above 30% on memtable inserts).

use std::hint::black_box;
use std::time::{Duration, Instant};

use softshell_core::crc32c::crc32c;
use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::db::{StorageOptions, StorageStats};
use softshell_storage::key::Sequence;
use softshell_storage::memtable::MemTable;

use super::{BATCH_BYTES, ENTRY_BYTES, SEED, background_seconds, open, put};
use crate::data;
use crate::error::BenchError;
use crate::harness::{Env, Run, Workload, nanos_since};
use crate::machine::process_cpu_time;

/// The commits in each run of `random_write`: about 116 MB of keys and
/// values, which fill the default 64 MiB memtable once.
const WRITES: usize = 1_000_000;

/// The batches whose inserts and checksums are timed together when
/// `random_write` measures them alone, so the timer's own cost, about
/// 20 ns a call, doesn't count toward them.
const CHUNK: usize = 10_000;

/// The `random_write` workload: each commit puts one key drawn uniformly
/// from 2^64 with a 100-byte value.
pub(crate) struct RandomWrite;

/// The commit `random_write` makes with `rng`'s next draws.
fn random_put(rng: &mut Pcg32) -> Result<WriteBatch, BenchError> {
    let key = data::scattered_key(rng.next_u64());
    put(&key, &data::value(rng))
}

impl Workload for RandomWrite {
    fn name(&self) -> &'static str {
        "random_write"
    }

    fn run(&mut self, env: &Env, run: u32) -> Result<Run, BenchError> {
        let dir = env.fresh("db")?;
        let storage = open(&env.vfs, &dir, StorageOptions::default())?;
        let mut rng = Pcg32::new(SEED, u64::from(run));
        let cpu_before = process_cpu_time();
        let mut latencies = Vec::with_capacity(WRITES);
        let start = Instant::now();
        for _ in 0..WRITES {
            let batch = random_put(&mut rng)?;
            let write = Instant::now();
            storage
                .write(batch, SyncPolicy::Never)
                .map_err(BenchError::storage("committing a write"))?;
            latencies.push(nanos_since(write));
        }
        let elapsed = start.elapsed();
        // The flush thread's work for these commits is part of their cost.
        storage
            .flush()
            .map_err(BenchError::storage("flushing the database"))?;
        let cpu = process_cpu_time()
            .zip(cpu_before)
            .map(|(after, before)| after.saturating_sub(before));
        let stats = storage.stats();
        storage
            .close()
            .map_err(BenchError::storage("closing the database"))?;
        let mut result = Run::timed(latencies, elapsed);
        let alone = measure_alone(run, &stats)?;
        result.extra = alone.shares(elapsed, cpu);
        result.extra.extend(background_seconds(&stats));
        Ok(result)
    }
}

/// The time the checksums and the memtable inserts of a `random_write` run
/// take when measured alone, on one thread.
#[derive(Debug, PartialEq)]
struct Alone {
    /// The checksums of the commits' WAL records.
    wal_checksums: Duration,
    /// The checksums of the SST blocks flushes and compactions wrote and
    /// read, estimated from their bytes and the rate of [`crc32c`] over
    /// 4 KiB blocks.
    sst_checksums: Duration,
    /// The memtable inserts, each with the replacement of the copy
    /// published before it.
    memtable_inserts: Duration,
}

impl Alone {
    /// The shares, as fractions, of the committing thread's time,
    /// `commits`, and of the process's CPU time for the run, `cpu`, when
    /// known, spent on checksums and on memtable inserts.
    fn shares(&self, commits: Duration, cpu: Option<Duration>) -> Vec<(&'static str, f64)> {
        let share = |part: Duration, whole: Duration| {
            if whole.is_zero() {
                0.0
            } else {
                part.as_secs_f64() / whole.as_secs_f64()
            }
        };
        let mut shares = vec![
            (
                "checksum_share_of_committing_thread",
                share(self.wal_checksums, commits),
            ),
            (
                "memtable_share_of_committing_thread",
                share(self.memtable_inserts, commits),
            ),
        ];
        if let Some(cpu) = cpu {
            shares.push((
                "checksum_share_of_cpu",
                share(self.wal_checksums + self.sst_checksums, cpu),
            ));
            shares.push(("memtable_share_of_cpu", share(self.memtable_inserts, cpu)));
        }
        shares
    }
}

/// Repeats run `run`'s commits without the engine around them: checksums
/// each one's WAL record, and inserts each one into a memtable that starts
/// over at the default 64 MiB and publishes a copy after each insert, as
/// the engine's does. Then estimates the checksums of the SST blocks that
/// `stats` says flushes and compactions wrote and read.
fn measure_alone(run: u32, stats: &StorageStats) -> Result<Alone, BenchError> {
    let memtable_bytes = StorageOptions::default().memtable_bytes;
    let mut rng = Pcg32::new(SEED, u64::from(run));
    let mut memtable = MemTable::new();
    let mut published = memtable.clone();
    let mut alone = Alone {
        wal_checksums: Duration::ZERO,
        sst_checksums: Duration::ZERO,
        memtable_inserts: Duration::ZERO,
    };
    let mut next = 1;
    let mut done = 0;
    while done < WRITES {
        let count = CHUNK.min(WRITES - done);
        let batches = (0..count)
            .map(|_| random_put(&mut rng))
            .collect::<Result<Vec<_>, _>>()?;
        let mut records = Vec::with_capacity(count);
        for (i, batch) in batches.iter().enumerate() {
            records.push(
                batch
                    .encode(sequence(next + i as u64)?)
                    .map_err(BenchError::storage("encoding a batch"))?,
            );
        }
        let start = Instant::now();
        let mut crc = 0;
        for record in &records {
            crc ^= crc32c(black_box(record));
        }
        alone.wal_checksums += start.elapsed();
        black_box(crc);
        let start = Instant::now();
        for batch in &batches {
            if memtable.data_bytes() >= memtable_bytes {
                memtable = MemTable::new();
            }
            insert_and_publish(&mut memtable, &mut published, sequence(next)?, batch)?;
            next += 1;
        }
        alone.memtable_inserts += start.elapsed();
        done += count;
    }
    let sst_bytes: u64 = stats
        .levels
        .iter()
        .map(|level| level.bytes_written + level.bytes_read)
        .sum();
    alone.sst_checksums = block_checksum_time(sst_bytes);
    Ok(alone)
}

/// Inserts `batch` into `memtable`, then replaces `published` with a copy
/// of it, as the engine publishes one to readers after each commit. The
/// copy shares the memtable's nodes, so the next insert copies each node
/// on its path instead of changing it in place, and the replaced copy's
/// nodes are freed: the cost of ADR-0009's copy-on-write memtable, which
/// an insert into a memtable nothing else holds doesn't pay.
fn insert_and_publish(
    memtable: &mut MemTable,
    published: &mut MemTable,
    first: Sequence,
    batch: &WriteBatch,
) -> Result<(), BenchError> {
    memtable
        .apply(first, batch)
        .map_err(BenchError::storage("inserting into a memtable"))?;
    *published = memtable.clone();
    Ok(())
}

/// Sequence number `n`.
fn sequence(n: u64) -> Result<Sequence, BenchError> {
    Sequence::new(n).ok_or(BenchError::Broken("a sequence number past the largest"))
}

/// The time [`crc32c`] takes over `bytes` in 4 KiB blocks, the size of an
/// SST data block, from the rate it runs at over 64 MiB of them.
fn block_checksum_time(bytes: u64) -> Duration {
    let buffer = vec![0x5A_u8; 64 << 20];
    let start = Instant::now();
    let mut crc = 0;
    for block in buffer.chunks(4096) {
        crc ^= crc32c(black_box(block));
    }
    let elapsed = start.elapsed();
    black_box(crc);
    // `as` is exact for sizes below 2^53 bytes.
    elapsed.mul_f64(bytes as f64 / buffer.len() as f64)
}

/// The entries in each run of `bulk_load_sorted`: about 232 MB of keys and
/// values, which fill the default 64 MiB memtable three times.
const BULK_ENTRIES: u64 = 2_000_000;

/// The puts in each `bulk_load_sorted` commit.
const BULK_BATCH: u64 = 1_000;

/// The `bulk_load_sorted` workload: commits of [`BULK_BATCH`] puts of keys
/// in ascending order, each with a 100-byte value, into an empty database,
/// then a flush. Its rate is the bytes of keys and values over the time
/// from the first commit until the flush returns, when every byte is in an
/// SST file.
pub(crate) struct BulkLoadSorted;

impl Workload for BulkLoadSorted {
    fn name(&self) -> &'static str {
        "bulk_load_sorted"
    }

    fn run(&mut self, env: &Env, run: u32) -> Result<Run, BenchError> {
        let dir = env.fresh("db")?;
        let storage = open(&env.vfs, &dir, StorageOptions::default())?;
        let mut rng = Pcg32::new(SEED, u64::from(run));
        let batches = BULK_ENTRIES / BULK_BATCH;
        let mut latencies = Vec::with_capacity(usize::try_from(batches).unwrap_or(0));
        let start = Instant::now();
        for b in 0..batches {
            let mut batch = WriteBatch::new(BATCH_BYTES, &Limits::default());
            for i in b * BULK_BATCH..(b + 1) * BULK_BATCH {
                batch
                    .put(&data::sorted_key(i), &data::value(&mut rng))
                    .map_err(BenchError::storage("adding a put to a batch"))?;
            }
            let write = Instant::now();
            storage
                .write(batch, SyncPolicy::Never)
                .map_err(BenchError::storage("committing a batch"))?;
            latencies.push(nanos_since(write));
        }
        storage
            .flush()
            .map_err(BenchError::storage("flushing the database"))?;
        let elapsed = start.elapsed();
        let stats = storage.stats();
        storage
            .close()
            .map_err(BenchError::storage("closing the database"))?;
        Ok(Run {
            bytes: BULK_ENTRIES * ENTRY_BYTES,
            extra: background_seconds(&stats),
            ..Run::timed(latencies, elapsed)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_divide_by_the_committing_thread_and_by_cpu_time() {
        let alone = Alone {
            wal_checksums: Duration::from_millis(10),
            sst_checksums: Duration::from_millis(30),
            memtable_inserts: Duration::from_millis(100),
        };
        let shares = alone.shares(Duration::from_millis(500), Some(Duration::from_secs(1)));
        assert_eq!(
            shares,
            [
                ("checksum_share_of_committing_thread", 0.02),
                ("memtable_share_of_committing_thread", 0.2),
                ("checksum_share_of_cpu", 0.04),
                ("memtable_share_of_cpu", 0.1),
            ]
        );
        // Without the CPU time, only the committing thread's shares.
        let shares = alone.shares(Duration::from_millis(500), None);
        assert_eq!(shares.len(), 2);
        let shares = alone.shares(Duration::ZERO, Some(Duration::ZERO));
        assert!(shares.iter().all(|&(_, share)| share == 0.0));
    }

    #[test]
    fn each_insert_publishes_a_copy_of_the_memtable() {
        let mut rng = Pcg32::new(SEED, 0);
        let mut memtable = MemTable::new();
        let mut published = memtable.clone();
        for n in 1..=3 {
            let batch = random_put(&mut rng).expect("the put fits the batch");
            let first = sequence(n).expect("in range");
            insert_and_publish(&mut memtable, &mut published, first, &batch)
                .expect("the batch applies");
            assert_eq!(published.len(), usize::try_from(n).expect("fits"));
            assert_eq!(published.last_sequence(), first);
            assert_eq!(published.data_bytes(), memtable.data_bytes());
        }
    }

    #[test]
    fn checksum_time_grows_with_the_bytes() {
        assert_eq!(block_checksum_time(0), Duration::ZERO);
        assert!(block_checksum_time(1 << 30) > Duration::ZERO);
    }
}
