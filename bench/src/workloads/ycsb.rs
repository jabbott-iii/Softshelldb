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

//! The YCSB-style workloads, after the Yahoo! Cloud Serving Benchmark's
//! core workloads A, B, C, E, and F, run on the storage engine on one
//! thread. They report numbers without a budget.
//!
//! Each loads the same database as `point_read_cached`, 250,000 keys with
//! 100-byte values, then runs operations on keys that the Zipfian generator
//! picks, so a few keys get most of them. Every read takes a new snapshot,
//! so it sees the writes before it, and every write is one commit without
//! a sync.
//!
//! | Workload | Operations |
//! | :- | :- |
//! | `ycsb_a` | 50% reads, 50% updates |
//! | `ycsb_b` | 95% reads, 5% updates |
//! | `ycsb_c` | reads only |
//! | `ycsb_e` | 95% scans of 1 to 100 keys, 5% inserts of new keys |
//! | `ycsb_f` | 50% reads, 50% reads that write the key back changed |

use std::hint::black_box;
use std::ops::Bound;
use std::time::Instant;

use softshell_core::rng::Pcg32;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::db::Storage;
use softshell_storage::iter::{Direction, KeyRange};

use super::reads::{KEYS, loaded};
use super::{SEED, put};
use crate::data::{self, Zipfian};
use crate::error::BenchError;
use crate::harness::{Env, NOT_PREPARED, Run, Workload, nanos_since};

/// The operations in each run.
const OPS: usize = 200_000;

/// The longest scan of `ycsb_e`.
const MAX_SCAN: u64 = 100;

/// Which of YCSB's core workloads to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mix {
    A,
    B,
    C,
    E,
    F,
}

/// One operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Read,
    Update,
    Scan,
    Insert,
    ReadModifyWrite,
}

impl Mix {
    /// The operation that `percent`, from 0 to 99, picks.
    fn op(self, percent: u64) -> Op {
        match self {
            Self::A => {
                if percent < 50 {
                    Op::Read
                } else {
                    Op::Update
                }
            }
            Self::B => {
                if percent < 95 {
                    Op::Read
                } else {
                    Op::Update
                }
            }
            Self::C => Op::Read,
            Self::E => {
                if percent < 95 {
                    Op::Scan
                } else {
                    Op::Insert
                }
            }
            Self::F => {
                if percent < 50 {
                    Op::Read
                } else {
                    Op::ReadModifyWrite
                }
            }
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::A => "ycsb_a",
            Self::B => "ycsb_b",
            Self::C => "ycsb_c",
            Self::E => "ycsb_e",
            Self::F => "ycsb_f",
        }
    }
}

/// A YCSB-style workload.
pub(crate) struct Ycsb {
    mix: Mix,
    storage: Option<Storage>,
    /// The keys the database holds: [`KEYS`], and the inserts of `ycsb_e`
    /// after them.
    keys: u64,
    zipf: Zipfian,
}

impl Ycsb {
    pub(crate) fn new(mix: Mix) -> Self {
        Self {
            mix,
            storage: None,
            keys: KEYS,
            zipf: Zipfian::new(KEYS, Zipfian::THETA),
        }
    }
}

impl Workload for Ycsb {
    fn name(&self) -> &'static str {
        self.mix.name()
    }

    fn prepare(&mut self, env: &Env) -> Result<(), BenchError> {
        self.storage = Some(loaded(env)?);
        self.keys = KEYS;
        Ok(())
    }

    fn run(&mut self, _env: &Env, run: u32) -> Result<Run, BenchError> {
        let storage = self.storage.as_ref().ok_or(NOT_PREPARED)?;
        let mut rng = Pcg32::new(SEED, u64::from(run));
        let mut latencies = Vec::with_capacity(OPS);
        let start = Instant::now();
        for _ in 0..OPS {
            let op = self.mix.op(rng.range(0..100));
            let key = data::scattered_key(self.zipf.next(&mut rng));
            let began = Instant::now();
            match op {
                Op::Read => read(storage, &key)?,
                Op::Update => write(storage, &key, &mut rng)?,
                Op::Scan => scan(storage, &key, rng.range(1..MAX_SCAN + 1))?,
                Op::Insert => {
                    write(storage, &data::scattered_key(self.keys), &mut rng)?;
                    self.keys += 1;
                }
                Op::ReadModifyWrite => {
                    read(storage, &key)?;
                    write(storage, &key, &mut rng)?;
                }
            }
            latencies.push(nanos_since(began));
        }
        Ok(Run::timed(latencies, start.elapsed()))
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

/// Reads `key`, which the database holds, at a new snapshot.
fn read(storage: &Storage, key: &[u8]) -> Result<(), BenchError> {
    let value = storage
        .get(key, &storage.snapshot())
        .map_err(BenchError::storage("reading a key"))?;
    if black_box(value).is_none() {
        return Err(BenchError::Broken(
            "a key the workload loaded reads as missing",
        ));
    }
    Ok(())
}

/// Puts a new value from `rng` under `key`.
fn write(storage: &Storage, key: &[u8], rng: &mut Pcg32) -> Result<(), BenchError> {
    storage
        .write(put(key, &data::value(rng))?, SyncPolicy::Never)
        .map_err(BenchError::storage("committing a write"))?;
    Ok(())
}

/// Reads up to `count` keys from `start` on, at a new snapshot.
fn scan(storage: &Storage, start: &[u8], count: u64) -> Result<(), BenchError> {
    let snapshot = storage.snapshot();
    let range = KeyRange::new(Bound::Included(start), Bound::Unbounded);
    let iter = storage
        .iter(range, &snapshot, Direction::Forward)
        .map_err(BenchError::storage("starting a scan"))?;
    for entry in iter.take(usize::try_from(count).unwrap_or(usize::MAX)) {
        black_box(entry.map_err(BenchError::storage("scanning"))?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The share of each operation over every percent.
    fn shares(mix: Mix) -> Vec<(Op, usize)> {
        let mut counts: Vec<(Op, usize)> = Vec::new();
        for percent in 0..100 {
            let op = mix.op(percent);
            match counts.iter_mut().find(|(o, _)| *o == op) {
                Some((_, n)) => *n += 1,
                None => counts.push((op, 1)),
            }
        }
        counts
    }

    #[test]
    fn each_mix_has_ycsbs_proportions() {
        assert_eq!(shares(Mix::A), [(Op::Read, 50), (Op::Update, 50)]);
        assert_eq!(shares(Mix::B), [(Op::Read, 95), (Op::Update, 5)]);
        assert_eq!(shares(Mix::C), [(Op::Read, 100)]);
        assert_eq!(shares(Mix::E), [(Op::Scan, 95), (Op::Insert, 5)]);
        assert_eq!(shares(Mix::F), [(Op::Read, 50), (Op::ReadModifyWrite, 50)]);
    }
}
