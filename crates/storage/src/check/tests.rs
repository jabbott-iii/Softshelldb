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

//! Unit tests of the level invariants that `check` and the `dev` check
//! after each install look for, over versions built by hand.

#![expect(
    clippy::indexing_slicing,
    reason = "test code indexes with known-good values"
)]

use std::sync::Arc;

use super::*;
use crate::key::{InternalKey, ValueKind};

fn seq(n: u64) -> Sequence {
    Sequence::new(n).unwrap()
}

/// A file whose user keys run from `keys.0` to `keys.1`, and whose sequence
/// numbers run from 1 to `largest`.
fn file(number: u64, keys: (&str, &str), largest: u64) -> Arc<FileMeta> {
    Arc::new(FileMeta {
        number,
        size: 100,
        smallest: InternalKey::new(keys.0.as_bytes(), seq(largest), ValueKind::Put),
        largest: InternalKey::new(keys.1.as_bytes(), seq(1), ValueKind::Put),
        smallest_sequence: seq(1),
        largest_sequence: seq(largest),
    })
}

/// A version with `level0` at level 0 and `level1` at level 1.
fn version(level0: Vec<Arc<FileMeta>>, level1: Vec<Arc<FileMeta>>) -> Version {
    let mut levels: [Vec<Arc<FileMeta>>; crate::version::LEVELS] = Default::default();
    levels[0] = level0;
    levels[1] = level1;
    Version::from_levels(levels)
}

fn level(n: u8) -> Level {
    Level::new(n).unwrap()
}

#[test]
fn a_version_that_keeps_the_invariants_has_no_problem() {
    // Level 0 files may overlap; level 1 files may not.
    let version = version(
        vec![file(1, ("a", "m"), 5), file(2, ("c", "z"), 9)],
        vec![file(3, ("a", "f"), 4), file(4, ("g", "p"), 4)],
    );
    assert_eq!(level_problems(&version, seq(9)), []);
}

#[test]
fn a_file_with_a_sequence_number_past_the_last_is_a_problem() {
    let version = version(vec![file(1, ("a", "m"), 10)], vec![file(2, ("n", "p"), 3)]);
    assert_eq!(
        level_problems(&version, seq(9)),
        [ManifestError::SequencePastLast {
            number: 1,
            largest: seq(10),
            last: seq(9),
        }]
    );
}

#[test]
fn a_file_whose_smallest_key_comes_after_its_largest_is_a_problem() {
    let version = version(vec![file(1, ("m", "a"), 5)], Vec::new());
    assert_eq!(
        level_problems(&version, seq(9)),
        [ManifestError::BadFile {
            number: 1,
            offset: 0,
        }]
    );
}

#[test]
fn files_of_a_deeper_level_that_share_a_user_key_or_are_out_of_order_are_problems() {
    // Files 2 and 3 share `f`, and file 5 comes before file 4.
    let version = version(
        Vec::new(),
        vec![
            file(2, ("a", "f"), 4),
            file(3, ("f", "h"), 4),
            file(4, ("p", "r"), 4),
            file(5, ("k", "m"), 4),
        ],
    );
    assert_eq!(
        level_problems(&version, seq(9)),
        [
            ManifestError::Overlap {
                level: level(1),
                number: 3,
            },
            ManifestError::Overlap {
                level: level(1),
                number: 5,
            },
        ]
    );
}

#[test]
fn a_report_is_sound_only_with_no_problem_and_displays_each_one() {
    let mut report = CheckReport {
        tables: 2,
        data_blocks: 3,
        entries: 40,
        manifest_edits: 5,
        wal_segments: 1,
        wal_batches: 6,
        ..CheckReport::default()
    };
    assert!(report.is_sound());
    assert_eq!(
        report.to_string(),
        "problems: 0, SST files: 2, data blocks: 3, entries: 40, manifest edits: 5, WAL segments: 1, WAL batches: 6"
    );
    report.problems.push(StorageError::Corruption {
        file: "db/000007.sst".into(),
        offset: 0,
        detail: CorruptionDetail::MissingFile,
    });
    assert!(!report.is_sound());
    assert_eq!(
        report.to_string(),
        format!(
            "problems: 1, SST files: 2, data blocks: 3, entries: 40, manifest edits: 5, WAL segments: 1, WAL batches: 6\n- {}",
            Chain::new(&report.problems[0])
        )
    );
}
