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

//! The block cache and the table cache through the public API: a read the
//! caches serve reads nothing from the files, options of 0 turn them off,
//! and a file that a compaction deletes leaves the table cache, so the
//! cache doesn't hold it open. The unit tests in `src/cache/tests.rs` cover
//! eviction and the caches' bounds.

mod counting;

use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use softshell_core::limits::Limits;
use softshell_platform::vfs::Vfs;
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{Snapshot, Storage, StorageOptions};
use softshell_storage::iter::KeyRange;

use counting::CountingVfs;

/// The reads that open an SST file: its footer, then its metaindex,
/// index, filter, and properties blocks.
const OPEN_READS: u64 = 5;

fn dir() -> &'static Path {
    Path::new("db")
}

fn key(n: u32) -> Vec<u8> {
    format!("key{n:07}").into_bytes()
}

fn value(n: u32) -> Vec<u8> {
    format!("value{n:011}").into_bytes()
}

/// Options that flush and compact on the committing thread, and compact
/// only when `compact_range` asks.
fn inline() -> StorageOptions {
    let mut options = StorageOptions::default();
    options.background = BackgroundMode::Inline;
    options.l0_compaction_trigger = NonZeroUsize::MAX;
    options
}

fn open(vfs: &Arc<CountingVfs>, options: StorageOptions) -> Storage {
    let vfs: Arc<dyn Vfs> = Arc::clone(vfs) as Arc<dyn Vfs>;
    Storage::open(vfs, dir(), options).expect("the database opens")
}

/// Commits a put of each key in `keys`, then flushes them to an SST file.
fn flush(storage: &Storage, keys: Range<u32>) {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for n in keys {
        batch
            .put(&key(n), &value(n))
            .expect("the put fits the batch");
    }
    storage
        .write(batch, SyncPolicy::Never)
        .expect("the commit succeeds");
    storage.flush().expect("the flush succeeds");
}

fn get(storage: &Storage, n: u32, at: &Snapshot) -> Option<Vec<u8>> {
    storage.get(&key(n), at).expect("the lookup succeeds")
}

#[test]
fn a_read_the_caches_serve_reads_nothing_from_the_files() {
    let vfs = Arc::new(CountingVfs::new());
    let storage = open(&vfs, inline());
    // 100 keys of about 30 bytes: one data block.
    flush(&storage, 0..100);
    let at = storage.snapshot();
    let before = vfs.counts();
    assert_eq!(get(&storage, 5, &at), Some(value(5)));
    let first = vfs.counts();
    assert_eq!(first.opens - before.opens, 1);
    assert_eq!(first.reads - before.reads, OPEN_READS + 1);
    // The same key, then another in the same block.
    assert_eq!(get(&storage, 5, &at), Some(value(5)));
    assert_eq!(get(&storage, 99, &at), Some(value(99)));
    assert_eq!(vfs.counts(), first);
}

#[test]
fn the_table_cache_opens_each_file_once() {
    let vfs = Arc::new(CountingVfs::new());
    let mut options = inline();
    options.block_cache_bytes = 0;
    let storage = open(&vfs, options);
    // About 60 KiB: several data blocks.
    flush(&storage, 0..2000);
    let at = storage.snapshot();
    let before = vfs.counts();
    assert_eq!(get(&storage, 0, &at), Some(value(0)));
    let first = vfs.counts();
    assert_eq!(first.opens - before.opens, 1);
    assert_eq!(first.reads - before.reads, OPEN_READS + 1);
    // With the block cache off, each lookup reads its data block, and
    // nothing else.
    for n in (100..2000).step_by(100) {
        let before = vfs.counts();
        assert_eq!(get(&storage, n, &at), Some(value(n)));
        let after = vfs.counts();
        assert_eq!(after.opens, before.opens, "key {n}");
        assert_eq!(after.reads - before.reads, 1, "key {n}");
    }
}

#[test]
fn caches_of_zero_open_and_read_the_file_every_time() {
    let vfs = Arc::new(CountingVfs::new());
    let mut options = inline();
    options.block_cache_bytes = 0;
    options.max_open_files = 0;
    let storage = open(&vfs, options);
    flush(&storage, 0..100);
    let at = storage.snapshot();
    for _ in 0..3 {
        let before = vfs.counts();
        assert_eq!(get(&storage, 5, &at), Some(value(5)));
        let after = vfs.counts();
        assert_eq!(after.opens - before.opens, 1);
        assert_eq!(after.reads - before.reads, OPEN_READS + 1);
        // No cache keeps the file open after the read.
        assert!(vfs.open_tables().is_empty());
    }
}

/// A database of three level-0 files, each read once, so the table cache
/// holds all three open.
fn three_cached_files() -> (Arc<CountingVfs>, Storage) {
    let vfs = Arc::new(CountingVfs::new());
    let storage = open(&vfs, inline());
    for round in 0..3 {
        flush(&storage, round * 100..round * 100 + 100);
    }
    let at = storage.snapshot();
    for n in [0, 100, 200] {
        assert_eq!(get(&storage, n, &at), Some(value(n)));
    }
    let tables = vfs.tables(dir());
    assert_eq!(tables.len(), 3);
    assert_eq!(vfs.open_tables(), tables);
    (vfs, storage)
}

#[test]
fn a_file_a_compaction_deletes_leaves_the_table_cache() {
    let (vfs, storage) = three_cached_files();
    let old = vfs.tables(dir());
    storage
        .compact_range(KeyRange::all())
        .expect("the compaction succeeds");
    let new = vfs.tables(dir());
    assert!(old.is_disjoint(&new), "the compaction replaced every file");
    // The replaced files are deleted and closed, and the new ones aren't
    // open yet.
    assert!(vfs.open_tables().is_empty(), "{:?}", vfs.open_tables());
    let at = storage.snapshot();
    for n in [0, 150, 299] {
        assert_eq!(get(&storage, n, &at), Some(value(n)));
    }
    assert!(vfs.open_tables().is_subset(&new));
}

#[test]
fn a_file_a_snapshot_pins_stays_cached_until_it_is_deleted() {
    let (vfs, storage) = three_cached_files();
    let old = vfs.tables(dir());
    let pinned = storage.snapshot();
    storage
        .compact_range(KeyRange::all())
        .expect("the compaction succeeds");
    // The snapshot still lists the old files, so they stay on disk, and
    // its reads find them in the table cache.
    assert!(old.is_subset(&vfs.tables(dir())));
    let before = vfs.counts();
    for n in [0, 150, 299] {
        assert_eq!(get(&storage, n, &pinned), Some(value(n)));
    }
    assert_eq!(vfs.counts().opens, before.opens);
    assert_eq!(vfs.open_tables(), old);
    // Once it is gone, the next flush deletes them, and the cache lets
    // them close.
    drop(pinned);
    flush(&storage, 300..301);
    let left = vfs.tables(dir());
    assert!(old.is_disjoint(&left), "the old files are deleted");
    assert!(vfs.open_tables().is_empty(), "{:?}", vfs.open_tables());
}
