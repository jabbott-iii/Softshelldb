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

use std::num::NonZeroUsize;

use softshell_core::log::{self, Level};

use super::*;

fn count(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

fn options(trigger: usize, slowdown: usize, stop: usize) -> StorageOptions {
    StorageOptions {
        l0_compaction_trigger: count(trigger),
        l0_slowdown: count(slowdown),
        l0_stop: count(stop),
        ..StorageOptions::default()
    }
}

/// The messages of the `info` records `f` logs on this thread.
fn info_lines(f: impl FnOnce()) -> Vec<String> {
    let ((), entries) = log::capture(f);
    entries
        .into_iter()
        .filter(|entry| entry.level == Level::Info)
        .map(|entry| entry.message)
        .collect()
}

#[test]
fn the_default_rules_are_the_specs() {
    assert_eq!(
        Rules::from_options(&StorageOptions::default()),
        Rules {
            l0_slowdown: 8,
            l0_stop: 12,
            max_immutables: 2,
            timeout: None,
        }
    );
}

#[test]
fn thresholds_at_or_above_the_trigger_are_kept() {
    let rules = Rules::from_options(&options(4, 4, 5));
    assert_eq!((rules.l0_slowdown, rules.l0_stop), (4, 5));
    // A stop below the slowdown is kept too: it only means commits stop
    // before they would slow down.
    let rules = Rules::from_options(&options(2, 9, 3));
    assert_eq!((rules.l0_slowdown, rules.l0_stop), (9, 3));
}

#[test]
fn thresholds_below_the_trigger_act_as_the_trigger() {
    let rules = Rules::from_options(&options(6, 5, 1));
    assert_eq!((rules.l0_slowdown, rules.l0_stop), (6, 6));
    // A trigger that holds compaction off holds backpressure off.
    let rules = Rules::from_options(&options(usize::MAX, 8, 12));
    assert_eq!((rules.l0_slowdown, rules.l0_stop), (usize::MAX, usize::MAX));
}

#[test]
fn the_memtable_bound_and_the_timeout_come_from_the_options() {
    let options = StorageOptions {
        max_immutable_memtables: count(5),
        stall_timeout: Some(Duration::from_millis(250)),
        ..StorageOptions::default()
    };
    let rules = Rules::from_options(&options);
    assert_eq!(
        (rules.max_immutables, rules.timeout),
        (5, Some(Duration::from_millis(250)))
    );
}

#[test]
fn a_stall_logs_its_cause_and_threshold_when_it_starts() {
    let lines = info_lines(|| {
        Stall {
            cause: Cause::Compaction,
            found: 12,
            limit: 12,
        }
        .log_start();
        Stall {
            cause: Cause::Flush,
            found: 3,
            limit: 2,
        }
        .log_start();
    });
    assert_eq!(
        lines,
        [
            "commits stall until compaction brings the level-0 file count, 12, below l0_stop, 12",
            "commits stall until a flush brings the memtables waiting for the flush thread, 3, below max_immutable_memtables, 2",
        ]
    );
}

#[test]
fn a_stall_logs_how_long_it_lasted_and_how_it_ended() {
    let flush = Stall {
        cause: Cause::Flush,
        found: 2,
        limit: 2,
    };
    let compaction = Stall {
        cause: Cause::Compaction,
        ..flush
    };
    let lines = info_lines(|| {
        flush.log_end(&Ok(1), Duration::from_micros(4_999));
        compaction.log_end::<()>(&Err(StorageError::Stalled), Duration::from_millis(250));
        compaction.log_end::<()>(&Err(StorageError::Halted), Duration::from_millis(7));
    });
    assert_eq!(
        lines,
        [
            "commits resume after a 4 ms stall for a flush".to_owned(),
            format!(
                "a commit stopped waiting after a 250 ms stall for compaction: {}",
                StorageError::Stalled
            ),
            format!(
                "a commit stopped waiting after a 7 ms stall for compaction: {}",
                StorageError::Halted
            ),
        ]
    );
}

#[test]
fn a_slowdown_logs_its_start_and_its_end() {
    let lines = info_lines(|| {
        log_slowdown_start(9, 8);
        log_slowdown_end(Duration::from_millis(31), 8);
    });
    assert_eq!(
        lines,
        [
            "commits slow down by 1 ms each until compaction brings the level-0 file count, 9, below l0_slowdown, 8",
            "commits no longer slow down, after 31 ms: the level-0 file count is below l0_slowdown, 8",
        ]
    );
}
