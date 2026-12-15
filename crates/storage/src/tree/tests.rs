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

#![expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code indexes and counts with known-good values"
)]

use softshell_core::log::{self, Level as LogLevel};
use softshell_platform::mem::MemVfs;

use super::*;
use crate::batch::WriteBatch;
use crate::db::StorageOptions;
use crate::error::Measure;
use crate::key::Sequence;
use crate::manifest::{CURRENT_FILE, ROTATE_BYTES, manifest_name, read_current, read_manifest};
use crate::sst::{Table, table_name};
use crate::wal::{SegmentHeader, SegmentWriter};

const DB: Id = Id::from_u128(0x7EE);

fn dir() -> &'static Path {
    Path::new("db")
}

fn seq(n: u64) -> Sequence {
    Sequence::new(n).unwrap()
}

/// A tree over a new database in a `MemVfs`: WAL segment 1, which exists,
/// and manifest 2. It flushes only when a test calls `flush_front`.
fn tree(rotate_bytes: u64) -> (Arc<dyn Vfs>, Tree) {
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    vfs.create_dir_all(dir()).unwrap();
    let mut versions = VersionSet::new();
    let segment = versions.take_file_number();
    let manifest =
        ManifestWriter::create(&*vfs, dir(), versions.take_file_number(), DB, &versions).unwrap();
    write_current(&*vfs, dir(), 2).unwrap();
    SegmentWriter::create(
        &*vfs,
        dir(),
        SegmentHeader {
            database: DB,
            number: segment,
        },
    )
    .unwrap();
    let tree = Tree::new(
        Arc::clone(&vfs),
        dir(),
        DB,
        Limits::default(),
        versions,
        manifest,
        segment,
        rotate_bytes,
        Settings::from_options(&StorageOptions::default()),
        Caches::from_options(&StorageOptions::default()),
    );
    (vfs, tree)
}

/// A memtable of `count` puts, numbered from `first`.
fn memtable(first: u64, count: u64) -> MemTable {
    let mut memtable = MemTable::new();
    for n in first..first + count {
        let mut batch = WriteBatch::new(1 << 20, &Limits::default());
        batch
            .put(
                format!("key{n:03}").as_bytes(),
                format!("value{n}").as_bytes(),
            )
            .unwrap();
        memtable.apply(seq(n), &batch).unwrap();
    }
    memtable
}

/// Every version in SST file `number`, as (user key, sequence, value).
fn table_contents(vfs: &dyn Vfs, number: u64) -> Vec<(Vec<u8>, u64, Option<Vec<u8>>)> {
    let table = Table::open(vfs, &dir().join(table_name(number)), &Limits::default()).unwrap();
    table
        .iter()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.user_key().to_vec(),
                entry.sequence().get(),
                entry.value().map(<[u8]>::to_vec),
            )
        })
        .collect()
}

fn exists(vfs: &dyn Vfs, name: &str) -> bool {
    vfs.file_size(&dir().join(name)).is_ok()
}

#[test]
fn a_flush_writes_the_oldest_memtable_and_records_it() {
    let (vfs, tree) = tree(ROTATE_BYTES);
    assert!(!tree.flush_front().unwrap());
    let first = memtable(1, 5);
    let segment = tree.take_file_number().unwrap();
    assert_eq!(segment, 3);
    tree.queue(first.clone(), segment).unwrap();
    tree.queue(memtable(6, 2), 5).unwrap();

    assert!(tree.flush_front().unwrap());
    // The SST takes the next number, 4, and holds the memtable's versions.
    let expected: Vec<_> = first
        .iter()
        .map(|entry| {
            (
                entry.user_key().to_vec(),
                entry.sequence().get(),
                entry.value().map(<[u8]>::to_vec),
            )
        })
        .collect();
    assert_eq!(table_contents(&*vfs, 4), expected);
    let versions = tree.versions();
    let files: Vec<_> = versions
        .current()
        .all_files()
        .map(|(level, file)| {
            (
                level,
                file.number,
                file.smallest_sequence,
                file.largest_sequence,
            )
        })
        .collect();
    assert_eq!(files, [(Level::ZERO, 4, seq(1), seq(5))]);
    assert_eq!(
        (
            versions.log_number(),
            versions.last_sequence(),
            versions.next_file_number()
        ),
        (3, seq(5), 5)
    );
    // The manifest replays to the same version set, and segment 1 is gone.
    let replayed =
        read_manifest(&*vfs, &dir().join(manifest_name(2)), DB, &Limits::default()).unwrap();
    assert_eq!(replayed.versions, versions);
    assert!(!exists(&*vfs, "000001.wal"));
    // One memtable is left; the next flush takes it, and then none is.
    assert!(tree.flush_front().unwrap());
    assert_eq!(tree.versions().current().file_count(), 2);
    assert!(!tree.flush_front().unwrap());
}

#[test]
fn a_failed_delete_of_an_obsolete_segment_is_only_logged() {
    let (vfs, tree) = tree(ROTATE_BYTES);
    vfs.remove(&dir().join("000001.wal")).unwrap();
    tree.queue(memtable(1, 1), tree.take_file_number().unwrap())
        .unwrap();
    let (flushed, logs) = log::capture(|| tree.flush_front());
    assert!(flushed.unwrap());
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert_eq!(logs[0].level, LogLevel::Warn);
    // `join` puts the OS's separator in the path, `\` on Windows, so the
    // expected path is joined the same way.
    let expected = format!(
        "couldn't delete {}, which the database no longer needs; the next open deletes it: ",
        dir().join("000001.wal").display()
    );
    assert!(
        logs[0].message.starts_with(&expected),
        "{}",
        logs[0].message
    );
}

#[test]
fn a_flush_past_the_rotation_size_starts_a_new_manifest() {
    let (vfs, tree) = tree(0);
    tree.queue(memtable(1, 3), tree.take_file_number().unwrap())
        .unwrap();
    let (flushed, logs) = log::capture(|| tree.flush_front());
    assert!(flushed.unwrap());
    // Segment 3, SST 4, then manifest 5.
    assert_eq!(read_current(&*vfs, dir()).unwrap(), 5);
    assert!(!exists(&*vfs, &manifest_name(2)));
    let replayed =
        read_manifest(&*vfs, &dir().join(manifest_name(5)), DB, &Limits::default()).unwrap();
    assert_eq!(replayed.versions, tree.versions());
    assert_eq!(replayed.versions.next_file_number(), 6);
    let messages: Vec<_> = logs
        .iter()
        .map(|entry| (entry.level, entry.message.as_str()))
        .collect();
    let expected = format!(
        "manifest {} passed 0 bytes; the database now uses {}",
        dir().join(manifest_name(2)).display(),
        dir().join(manifest_name(5)).display()
    );
    assert_eq!(messages, [(LogLevel::Info, expected.as_str())]);
    assert!(exists(&*vfs, CURRENT_FILE));
}

#[test]
fn wait_flushed_hands_the_flushers_error_to_one_caller() {
    let (_vfs, tree) = tree(ROTATE_BYTES);
    // Nothing queued: nothing to wait for, even with no flush thread.
    tree.wait_flushed().unwrap();
    tree.flusher_started().unwrap();
    tree.queue(memtable(1, 1), tree.take_file_number().unwrap())
        .unwrap();
    let failure = StorageError::Limit {
        what: Measure::Block,
        max: 1,
        found: 2,
        location: None,
    };
    tree.flusher_gone(Some(failure));
    assert!(matches!(
        tree.wait_flushed(),
        Err(StorageError::Limit {
            what: Measure::Block,
            max: 1,
            found: 2,
            location: None
        })
    ));
    assert!(matches!(tree.wait_flushed(), Err(StorageError::Halted)));
}

#[test]
fn wait_for_work_returns_once_a_memtable_is_queued_or_the_tree_stops() {
    let (_vfs, tree) = tree(ROTATE_BYTES);
    tree.queue(memtable(1, 1), tree.take_file_number().unwrap())
        .unwrap();
    assert!(tree.wait_for_work().unwrap());
    tree.stop();
    assert!(!tree.wait_for_work().unwrap());
    assert_eq!(
        format!("{tree:?}"),
        format!("Tree {{ dir: \"db\", database: {DB:?}, .. }}")
    );
}
