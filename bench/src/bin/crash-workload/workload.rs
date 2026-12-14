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

//! The workload that a seed decides: an endless list of steps, each a
//! commit, a flush, or a close and reopen, and the state each commit
//! leaves.
//!
//! It is a module of its own because both halves of the program use it:
//! the run performs the steps, and the verifier replays the commits into a
//! [`Model`] to learn what the database must hold.

use std::collections::BTreeMap;

use softshell_core::rng::Pcg32;

/// The distinct keys the workload writes, so later commits overwrite and
/// delete what earlier ones put.
pub(crate) const KEYS: u64 = 400;

/// The most operations in one commit.
const MAX_OPS: u64 = 8;

/// The longest value, after its 9-byte prefix.
const MAX_FILL_BYTES: u64 = 300;

/// Out of every [`STEP_CHOICES`] steps, on average, this many are an
/// explicit flush, and [`REOPENS`] a close and reopen; the rest commit.
const FLUSHES: u64 = 4;

/// See [`FLUSHES`].
const REOPENS: u64 = 1;

/// See [`FLUSHES`].
const STEP_CHOICES: u64 = 256;

/// The PCG32 stream of the workload's choices.
const STREAM: u64 = 0xC4A5_4000;

/// One write of a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Op {
    /// Set `key` to `value`.
    Put {
        /// The key.
        key: Vec<u8>,
        /// The value.
        value: Vec<u8>,
    },
    /// Remove `key`.
    Delete {
        /// The key.
        key: Vec<u8>,
    },
}

/// What the workload does next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Commit these operations as one batch.
    Commit(Vec<Op>),
    /// Flush every commit so far to SST files.
    Flush,
    /// Close the database and open it again.
    Reopen,
}

/// The steps of one seed, in order. The same seed always gives the same
/// steps.
#[derive(Debug)]
pub(crate) struct Workload {
    rng: Pcg32,
    /// The commits made so far, which each value starts with.
    commits: u64,
}

impl Workload {
    /// The workload of `seed`, from its first step.
    pub(crate) const fn new(seed: u64) -> Self {
        Self {
            rng: Pcg32::new(seed, STREAM),
            commits: 0,
        }
    }

    /// The next step.
    pub(crate) fn next_step(&mut self) -> Step {
        let choice = self.rng.range(0..STEP_CHOICES);
        if choice < REOPENS {
            Step::Reopen
        } else if choice < REOPENS + FLUSHES {
            Step::Flush
        } else {
            Step::Commit(self.commit())
        }
    }

    /// The operations of the next commit, skipping the flushes and reopens
    /// before it, which leave the state as it is.
    pub(crate) fn next_commit(&mut self) -> Vec<Op> {
        loop {
            if let Step::Commit(ops) = self.next_step() {
                return ops;
            }
        }
    }

    /// One to [`MAX_OPS`] operations, about one in five a delete.
    fn commit(&mut self) -> Vec<Op> {
        self.commits = self.commits.saturating_add(1);
        let count = self.rng.range(1..MAX_OPS + 1);
        (0..count)
            .map(|index| {
                let key = key(self.rng.range(0..KEYS));
                if self.rng.range(0..5) == 0 {
                    Op::Delete { key }
                } else {
                    let value = self.value(index);
                    Op::Put { key, value }
                }
            })
            .collect()
    }

    /// A value that names its commit and its place in it, so a value left
    /// by the wrong commit never matches, then up to [`MAX_FILL_BYTES`]
    /// bytes: random ones, which SST blocks store as they are, or one byte
    /// repeated, which they compress.
    fn value(&mut self, index: u64) -> Vec<u8> {
        let mut value = self.commits.to_le_bytes().to_vec();
        value.push(index.to_le_bytes()[0]);
        let fill = self.rng.range(0..MAX_FILL_BYTES + 1);
        if self.rng.range(0..2) == 0 {
            value.extend((0..fill).map(|_| self.rng.next_u32().to_le_bytes()[0]));
        } else {
            let byte = self.rng.next_u32().to_le_bytes()[0];
            value.extend((0..fill).map(|_| byte));
        }
        value
    }
}

/// What the database holds after some number of the workload's commits:
/// each key's value, and the sequence number of the last operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Model {
    state: BTreeMap<Vec<u8>, Vec<u8>>,
    sequence: u64,
}

impl Model {
    /// Applies one commit's operations in order, each taking the next
    /// sequence number, as the storage engine numbers them.
    pub(crate) fn apply(&mut self, ops: &[Op]) {
        for op in ops {
            self.sequence = self.sequence.saturating_add(1);
            match op {
                Op::Put { key, value } => {
                    self.state.insert(key.clone(), value.clone());
                }
                Op::Delete { key } => {
                    self.state.remove(key);
                }
            }
        }
    }

    /// The sequence number of the last operation applied, or 0 before the
    /// first commit.
    pub(crate) const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Each key's value, in key order.
    pub(crate) const fn state(&self) -> &BTreeMap<Vec<u8>, Vec<u8>> {
        &self.state
    }
}

/// The key of the workload's key number `index`, as [`Workload`] writes it.
pub(crate) fn key(index: u64) -> Vec<u8> {
    format!("key{index:04}").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(seed: u64, count: usize) -> Vec<Step> {
        let mut workload = Workload::new(seed);
        (0..count).map(|_| workload.next_step()).collect()
    }

    #[test]
    fn a_seed_always_gives_the_same_steps() {
        assert_eq!(steps(7, 2000), steps(7, 2000));
        assert_ne!(steps(7, 50), steps(8, 50));
    }

    #[test]
    fn steps_hold_commits_flushes_and_reopens() {
        let all = steps(1, 20_000);
        let reopens = all.iter().filter(|s| matches!(s, Step::Reopen)).count();
        let flushes = all.iter().filter(|s| matches!(s, Step::Flush)).count();
        // 20,000 steps expect about 78 reopens and 312 flushes.
        assert!((40..160).contains(&reopens), "{reopens} reopens");
        assert!((200..450).contains(&flushes), "{flushes} flushes");
        for step in &all {
            if let Step::Commit(ops) = step {
                assert!((1..=8).contains(&ops.len()), "{} operations", ops.len());
            }
        }
    }

    #[test]
    fn commits_put_and_delete_keys_from_the_key_space() {
        let mut workload = Workload::new(3);
        let (mut puts, mut deletes) = (0, 0);
        let keys: Vec<Vec<u8>> = (0..KEYS).map(key).collect();
        for _ in 0..500 {
            for op in workload.next_commit() {
                match op {
                    Op::Put { key, value } => {
                        assert!(keys.contains(&key));
                        assert!((9..=309).contains(&value.len()), "{}", value.len());
                        puts += 1;
                    }
                    Op::Delete { key } => {
                        assert!(keys.contains(&key));
                        deletes += 1;
                    }
                }
            }
        }
        assert!(
            deletes > 0 && puts > 3 * deletes,
            "{puts} puts, {deletes} deletes"
        );
    }

    #[test]
    fn next_commit_skips_flushes_and_reopens() {
        let commits: Vec<Vec<Op>> = steps(5, 3000)
            .into_iter()
            .filter_map(|step| match step {
                Step::Commit(ops) => Some(ops),
                Step::Flush | Step::Reopen => None,
            })
            .collect();
        let mut workload = Workload::new(5);
        for ops in commits {
            assert_eq!(workload.next_commit(), ops);
        }
    }

    #[test]
    fn values_name_their_commit_and_place() {
        let mut workload = Workload::new(9);
        for commit in 1..=100_u64 {
            for (index, op) in workload.next_commit().into_iter().enumerate() {
                if let Op::Put { value, .. } = op {
                    assert_eq!(value.get(..8), Some(&commit.to_le_bytes()[..]));
                    assert_eq!(value.get(8).map(|&b| usize::from(b)), Some(index));
                }
            }
        }
    }

    #[test]
    fn the_model_applies_operations_in_order_one_sequence_each() {
        let put = |key: &[u8], value: &[u8]| Op::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        };
        let mut model = Model::default();
        assert_eq!(model.sequence(), 0);
        model.apply(&[put(b"a", b"1"), put(b"b", b"2")]);
        assert_eq!(model.sequence(), 2);
        // A later operation on the same key in one commit wins.
        model.apply(&[
            Op::Delete { key: b"a".to_vec() },
            put(b"b", b"3"),
            put(b"a", b"4"),
            Op::Delete { key: b"b".to_vec() },
        ]);
        assert_eq!(model.sequence(), 6);
        assert_eq!(
            model.state(),
            &BTreeMap::from([(b"a".to_vec(), b"4".to_vec())])
        );
    }
}
