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

//! The integrity check of an open database, [`Storage::check`], and the
//! [`CheckReport`] it returns.
//!
//! Reads find damage only in what they reach, and an open reads only the
//! files it needs to recover. The check reads everything the database
//! holds, so it finds damage that nothing has read yet, such as a changed
//! byte in an SST file that no read has reached. It goes on after each
//! problem, so one report lists them all:
//!
//! - `IDENTITY` holds this database's ID, and `CURRENT` reads.
//! - The manifest that `CURRENT` names replays in full, with no torn last
//!   edit, and builds exactly the version the engine reads.
//! - That version keeps the level invariants: no two files of levels 1–6
//!   share a user key, and no file holds a sequence number past the last
//!   one the manifest records.
//! - Each SST file the version lists exists, is the size, key range, and
//!   sequence range the manifest records, and reads in full: every data
//!   block is read and checked, then compared with the properties block,
//!   and every user key in it must pass the bloom filter.
//! - Each live WAL segment reads in full, with each batch right after the
//!   one before it. The newest segment may end in a torn tail, because
//!   commits may be appending to it while the check reads it. As at open,
//!   damage of a kind a cut-short write leaves, in the newest segment's
//!   last 32 KiB block, reads as a torn tail, so the check doesn't report
//!   it.
//!
//! The version and the list of WAL segments are read under the install
//! lock, which keeps the files of that version on disk until the check
//! ends. Commits, flushes, and compactions go on meanwhile, so a WAL
//! segment that a flush deletes during the check is skipped.
//!
//! [`Storage::check`]: crate::db::Storage::check

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use std::fmt;
use std::io;
use std::path::Path;

use softshell_codec::framing::FilePosition;
use softshell_core::error::Chain;
use softshell_core::limits::Limits;
use softshell_platform::error::VfsErrorKind;

use crate::error::{CorruptionDetail, StorageError};
use crate::key::Sequence;
use crate::manifest::{IDENTITY_FILE, ManifestError, corruption, replay_at};
use crate::sst::{Table, table_name};
use crate::tree::{CheckView, Tree};
use crate::version::{FileMeta, Level, Version, VersionSet};
use crate::wal::{Replayer, read_file, segment_name};

#[cfg(test)]
mod tests;

/// What [`Storage::check`](crate::db::Storage::check) found, and how much
/// it read.
///
/// The database is sound when [`problems`](Self::problems) is empty. New
/// fields may come in any release.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct CheckReport {
    /// Every problem found, in the order the check found them. Each names
    /// its file: a [`StorageError::Corruption`] names the file and the
    /// offset of the damage, or 0 for a problem of the file as a whole; a
    /// [`StorageError::Io`] names the file it couldn't read; and a
    /// [`StorageError::Limit`] names where it read a size past the
    /// database's limits.
    pub problems: Vec<StorageError>,
    /// The SST files read.
    pub tables: u64,
    /// The data blocks read and checked.
    pub data_blocks: u64,
    /// The entries in those blocks: versions of keys, tombstones included.
    pub entries: u64,
    /// The edits the manifest replayed.
    pub manifest_edits: u64,
    /// The WAL segments read.
    pub wal_segments: u64,
    /// The write batches in those segments.
    pub wal_batches: u64,
}

impl CheckReport {
    /// Whether the check found no problem.
    #[must_use]
    pub fn is_sound(&self) -> bool {
        self.problems.is_empty()
    }
}

impl fmt::Display for CheckReport {
    /// One line of counts, then each problem, with its causes, on a line
    /// of its own. It shows no byte of a key or a value,
    /// so it is safe to log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "problems: {}, SST files: {}, data blocks: {}, entries: {}, manifest edits: {}, WAL segments: {}, WAL batches: {}",
            self.problems.len(),
            self.tables,
            self.data_blocks,
            self.entries,
            self.manifest_edits,
            self.wal_segments,
            self.wal_batches
        )?;
        for problem in &self.problems {
            write!(f, "\n- {}", Chain::new(problem))?;
        }
        Ok(())
    }
}

/// Checks the database whose tree is `tree` and whose limits are `limits`,
/// as the [module docs](self) describe.
pub(crate) fn run(tree: &Tree, limits: &Limits) -> CheckReport {
    let CheckView {
        database,
        versions,
        segments,
        identity,
        manifest,
        current,
        manifest_bytes,
        manifest_failed,
    } = tree.check_view();
    let mut report = CheckReport::default();
    match identity {
        Ok(found) if found == database => {}
        Ok(found) => report.problems.push(corruption(
            &tree.dir().join(IDENTITY_FILE),
            0,
            CorruptionDetail::ForeignDatabase {
                expected: database,
                found,
            },
        )),
        Err(error) => report.problems.push(error),
    }
    if let Err(error) = current {
        report.problems.push(error);
    }
    match manifest_bytes {
        Ok(bytes) => {
            let position = if manifest_failed {
                FilePosition::Last
            } else {
                FilePosition::Earlier
            };
            match replay_at(&manifest, &bytes, database, limits, position) {
                Ok(replayed) => {
                    report.manifest_edits = replayed.edits;
                    // A write to the manifest that failed may have left an
                    // edit the engine never installed, so the two may
                    // differ then without damage.
                    if !manifest_failed && !same_version(&replayed.versions, &versions) {
                        let end = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                        report.problems.push(corruption(
                            &manifest,
                            end,
                            CorruptionDetail::DiffersFromManifest,
                        ));
                    }
                }
                Err(error) => report.problems.push(error),
            }
        }
        Err(error) => report.problems.push(error),
    }
    for error in level_problems(versions.current(), versions.last_sequence()) {
        report
            .problems
            .push(corruption(&manifest, 0, CorruptionDetail::Manifest(error)));
    }
    for (_, file) in versions.current().all_files() {
        check_table(tree, file, limits, &mut report);
    }
    check_wal(tree, &versions, &segments, limits, &mut report);
    report
}

/// Whether `replayed`, from the manifest, records what `engine` reads: the
/// same files in each level, the same log number, and the same last
/// sequence number. The engine takes file numbers before an edit records
/// them, so its next file number may be past the manifest's.
fn same_version(replayed: &VersionSet, engine: &VersionSet) -> bool {
    replayed.current() == engine.current()
        && replayed.log_number() == engine.log_number()
        && replayed.last_sequence() == engine.last_sequence()
        && replayed.next_file_number() <= engine.next_file_number()
}

/// The level invariants that `version`, whose last sequence number is
/// `last`, breaks: invariant 6 in the storage spec, that no two files of a
/// level past level 0 share a user key and that such a level is in key
/// order; invariant 7, that no file holds a sequence number past `last`;
/// and that no file's smallest key comes after its largest. The version
/// set refuses an edit that would break one, so only a bug finds one.
pub(crate) fn level_problems(version: &Version, last: Sequence) -> Vec<ManifestError> {
    let mut problems = Vec::new();
    for (_, file) in version.all_files() {
        if file.smallest > file.largest {
            problems.push(ManifestError::BadFile {
                number: file.number,
                offset: 0,
            });
        }
        if file.largest_sequence > last {
            problems.push(ManifestError::SequencePastLast {
                number: file.number,
                largest: file.largest_sequence,
                last,
            });
        }
    }
    for level in (1..=Level::MAX.get()).filter_map(Level::new) {
        for pair in version.files(level).windows(2) {
            if let [before, after] = pair
                && before.largest.user_key() >= after.smallest.user_key()
            {
                problems.push(ManifestError::Overlap {
                    level,
                    number: after.number,
                });
            }
        }
    }
    problems
}

/// Checks SST file `file`: that it is there and is what the manifest
/// records, then every block of it.
fn check_table(tree: &Tree, file: &FileMeta, limits: &Limits, report: &mut CheckReport) {
    let path = tree.dir().join(table_name(file.number));
    let table = match Table::open(tree.vfs(), &path, limits) {
        Ok(table) => table,
        Err(error) => {
            report.problems.push(missing_if_not_found(error, &path));
            return;
        }
    };
    report.tables = report.tables.saturating_add(1);
    let properties = table.properties();
    if table.file_bytes() != file.size
        || properties.smallest != file.smallest
        || properties.largest != file.largest
        || properties.smallest_sequence != file.smallest_sequence
        || properties.largest_sequence != file.largest_sequence
    {
        report
            .problems
            .push(corruption(&path, 0, CorruptionDetail::DiffersFromManifest));
    }
    let tally = table.verify(&mut report.problems);
    report.data_blocks = report.data_blocks.saturating_add(tally.data_blocks);
    report.entries = report.entries.saturating_add(tally.entries);
}

/// Reads each of the WAL `segments`, oldest first, with each batch right
/// after the one before it, from `versions`' last sequence number on. The
/// newest may end in a torn tail. A segment that a flush deleted after the
/// install lock was released is skipped. After a skipped or damaged
/// segment, the next batch may start anywhere.
fn check_wal(
    tree: &Tree,
    versions: &VersionSet,
    segments: &std::collections::BTreeSet<u64>,
    limits: &Limits,
    report: &mut CheckReport,
) {
    let newest = segments.last().copied();
    let mut replayer = Replayer::new(tree.database(), versions.last_sequence(), *limits);
    for &number in segments {
        let path = tree.dir().join(segment_name(number));
        let bytes = match read_file(tree.vfs(), &path)
            .map_err(|error| missing_if_not_found(error, &path))
        {
            Ok(bytes) => bytes,
            Err(error) => {
                replayer.forget_anchor();
                let deleted = matches!(
                    error,
                    StorageError::Corruption {
                        detail: CorruptionDetail::MissingFile,
                        ..
                    }
                ) && !tree.segment_is_live(number);
                if !deleted {
                    report.problems.push(error);
                }
                continue;
            }
        };
        report.wal_segments = report.wal_segments.saturating_add(1);
        let position = if Some(number) == newest {
            FilePosition::Last
        } else {
            FilePosition::Earlier
        };
        let mut batches = 0_u64;
        let read = replayer.read_segment(&path, number, &bytes, position, |_, _| {
            batches = batches.saturating_add(1);
            Ok(())
        });
        report.wal_batches = report.wal_batches.saturating_add(batches);
        if let Err(error) = read {
            replayer.forget_anchor();
            report.problems.push(error);
        }
    }
}

/// `error`, from reading `path`, a file the database needs: corruption
/// when the file isn't there.
fn missing_if_not_found(error: StorageError, path: &Path) -> StorageError {
    match error {
        StorageError::Io(err) if err.kind() == VfsErrorKind::Io(io::ErrorKind::NotFound) => {
            corruption(path, 0, CorruptionDetail::MissingFile)
        }
        other => other,
    }
}
