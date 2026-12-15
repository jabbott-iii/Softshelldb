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

//! `Storage::stats`: each level's files and bytes, the work flushes and
//! compactions did on each, the bytes commits wrote, WAL syncs and how
//! many commits each covered, block cache hits and misses, data blocks
//! read, and bloom filter probes and false positives, each counted
//! exactly; and write and space amplification from them.
//!
//! The backpressure counters have their own tests, in `backpressure.rs`.

use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use softshell_core::limits::Limits;
use softshell_platform::fault::{DirProfile, FaultVfs};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::Vfs;
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{LevelStats, SYNC_BUCKETS, Storage, StorageOptions, StorageStats};
use softshell_storage::iter::KeyRange;

const WAIT: Duration = Duration::from_secs(10);

fn dir() -> &'static Path {
    Path::new("db")
}

fn open(vfs: &Arc<impl Vfs>, options: StorageOptions) -> Storage {
    let vfs: Arc<dyn Vfs> = vfs.clone();
    Storage::open(vfs, dir(), options).expect("the database opens")
}

/// Options under which only the test's own calls flush and compact.
fn inline() -> StorageOptions {
    let mut options = StorageOptions::default();
    options.background = BackgroundMode::Inline;
    options
}

fn put(storage: &Storage, key: &str, value: &str) {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    batch
        .put(key.as_bytes(), value.as_bytes())
        .expect("short keys and values fit the default limits");
    storage
        .write(batch, SyncPolicy::Always)
        .expect("the commit succeeds");
}

/// The size of each SST file in the database directory, by name.
fn table_sizes(vfs: &dyn Vfs) -> Vec<u64> {
    let mut names: Vec<String> = vfs
        .list_dir(dir())
        .expect("the directory lists")
        .into_iter()
        .map(|name| name.into_string().expect("the engine's names are UTF-8"))
        .filter(|name| name.ends_with(".sst"))
        .collect();
    names.sort();
    names
        .iter()
        .map(|name| vfs.file_size(&dir().join(name)).expect("the size reads"))
        .collect()
}

/// The read counters: block cache hits and misses, data blocks read, and
/// filter probes and false positives.
fn reads(stats: &StorageStats) -> [u64; 5] {
    [
        stats.block_cache_hits,
        stats.block_cache_misses,
        stats.data_blocks_read,
        stats.filter_probes,
        stats.filter_false_positives,
    ]
}

/// What `reads` counted between `before` and `after`.
fn read_delta(before: &StorageStats, after: &StorageStats) -> [u64; 5] {
    let (before, after) = (reads(before), reads(after));
    std::array::from_fn(|i| after[i] - before[i])
}

#[test]
fn a_new_database_counts_nothing() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    let stats = storage.stats();
    assert_eq!(stats, StorageStats::default());
    assert_eq!(stats.write_amplification(), None);
    assert_eq!(stats.space_amplification(), None);
}

#[test]
fn stats_count_each_level_and_what_flushes_and_compactions_did_to_it() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    put(&storage, "apple", "red");
    put(&storage, "banana", "yellow");
    storage.flush().expect("the flush succeeds");
    put(&storage, "cherry", "dark");
    storage.flush().expect("the flush succeeds");
    let flushed = table_sizes(&*vfs);
    assert_eq!(flushed.len(), 2);
    let flushed_bytes: u64 = flushed.iter().sum();

    let stats = storage.stats();
    assert_eq!(stats.user_bytes, 5 + 3 + 6 + 6 + 6 + 4);
    assert_eq!((stats.flushes, stats.compactions), (2, 0));
    assert_eq!(
        stats.levels[0],
        level(2, flushed_bytes, 0, 0, flushed_bytes)
    );
    assert!(
        stats.levels[1..]
            .iter()
            .all(|level| *level == LevelStats::default())
    );

    storage
        .compact_range(KeyRange::all())
        .expect("the compaction succeeds");
    let merged = table_sizes(&*vfs);
    assert_eq!(merged.len(), 1);
    let stats = storage.stats();
    assert_eq!((stats.flushes, stats.compactions), (2, 1));
    // Level 0 keeps what its flushes wrote, and counts what the
    // compaction read from it; the level the compaction wrote counts it.
    assert_eq!(
        stats.levels[0],
        level(0, 0, 0, flushed_bytes, flushed_bytes)
    );
    let into: Vec<usize> = (1..stats.levels.len())
        .filter(|&n| stats.levels[n].files > 0)
        .collect();
    let [into] = into.as_slice() else {
        panic!("expected one level to hold the compaction's file: {stats:?}");
    };
    assert_eq!(stats.levels[*into], level(1, merged[0], 1, 0, merged[0]));
    assert_eq!(
        stats.write_amplification(),
        Some((flushed_bytes + merged[0]) as f64 / stats.user_bytes as f64)
    );
    assert_eq!(stats.space_amplification(), Some(1.0));
    assert!(stats.flush_time > Duration::ZERO, "{stats:?}");
    assert!(stats.compaction_time > Duration::ZERO, "{stats:?}");
}

/// A level's stats: its files and bytes now, and the compactions into it,
/// the bytes read from it, and the bytes written into it.
fn level(files: usize, bytes: u64, compactions: u64, read: u64, written: u64) -> LevelStats {
    let mut level = LevelStats::default();
    level.files = files;
    level.bytes = bytes;
    level.compactions = compactions;
    level.bytes_read = read;
    level.bytes_written = written;
    level
}

#[test]
fn stats_count_each_wal_sync_by_the_commits_it_made_durable() {
    let vfs = Arc::new(FaultVfs::new(MemVfs::new(), DirProfile::Unix));
    let storage = Arc::new(open(&vfs, inline()));
    put(&storage, "solo", "1");
    // Sixteen commits: the first one's sync is held while the other 15
    // append, so one sync makes them all durable.
    let hold = vfs.hold_sync(1);
    let first = {
        let storage = Arc::clone(&storage);
        thread::spawn(move || put(&storage, "k00", "v"))
    };
    assert!(hold.wait_reached(WAIT), "the first commit reaches its sync");
    let others: Vec<_> = (1..16)
        .map(|i| {
            let storage = Arc::clone(&storage);
            thread::spawn(move || put(&storage, &format!("k{i:02}"), "v"))
        })
        .collect();
    while storage.writer_view().sequence().get() < 17 {
        thread::yield_now();
    }
    hold.release();
    first.join().expect("the first commit doesn't panic");
    for other in others {
        other.join().expect("a commit doesn't panic");
    }
    let stats = storage.stats();
    let mut buckets = [0; SYNC_BUCKETS];
    // `solo`'s sync and `k00`'s each made one commit durable; the next,
    // 15, in bucket 3, for 8–15.
    buckets[0] = 2;
    buckets[3] = 1;
    assert_eq!((stats.wal_syncs, stats.commits_per_sync), (3, buckets));
    assert_eq!(stats.user_bytes, 4 + 1 + 16 * (3 + 1));
}

#[test]
fn stats_count_block_cache_hits_misses_and_the_blocks_read_on_a_miss() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    put(&storage, "apple", "red");
    storage.flush().expect("the flush succeeds");
    let before = storage.stats();
    let get = || {
        storage
            .get(b"apple", &storage.snapshot())
            .expect("the read succeeds")
    };
    assert_eq!(get(), Some(b"red".to_vec()));
    let first = storage.stats();
    // A miss reads the block; the filter passes a key the file holds.
    assert_eq!(read_delta(&before, &first), [0, 1, 1, 1, 0]);
    assert_eq!(get(), Some(b"red".to_vec()));
    assert_eq!(read_delta(&first, &storage.stats()), [1, 0, 0, 1, 0]);
}

#[test]
fn with_no_block_cache_every_lookup_is_a_miss_that_reads_its_block() {
    let vfs = Arc::new(MemVfs::new());
    let mut options = inline();
    options.block_cache_bytes = 0;
    let storage = open(&vfs, options);
    put(&storage, "apple", "red");
    storage.flush().expect("the flush succeeds");
    let before = storage.stats();
    for _ in 0..3 {
        storage
            .get(b"apple", &storage.snapshot())
            .expect("the read succeeds");
    }
    assert_eq!(read_delta(&before, &storage.stats()), [0, 3, 3, 3, 0]);
}

#[test]
fn stats_count_each_filter_probe_and_each_false_positive() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    for n in 0..100 {
        put(&storage, &format!("k{n:03}"), "v");
    }
    storage.flush().expect("the flush succeeds");
    let before = storage.stats();
    // 990 keys the file doesn't hold, each between two it does, so a
    // probe the filter passes looks up one data block. A key past the
    // file's largest, `k099`, would skip the file without a probe.
    let mut found = 0;
    for n in 0..99 {
        for m in 0..10 {
            let key = format!("k{n:03}-{m}");
            if storage
                .get(key.as_bytes(), &storage.snapshot())
                .expect("the read succeeds")
                .is_some()
            {
                found += 1;
            }
        }
    }
    assert_eq!(found, 0);
    let [hits, misses, _, probes, false_positives] = read_delta(&before, &storage.stats());
    assert_eq!(probes, 990);
    assert_eq!(false_positives, hits + misses);
    // About 0.8% of absent keys pass a filter of 10 bits per key; the
    // hash is fixed, so so is the count.
    assert!(
        (1..50).contains(&false_positives),
        "{false_positives} false positives"
    );
    // A read of a key the file holds is no false positive.
    let before = storage.stats();
    storage
        .get(b"k050", &storage.snapshot())
        .expect("the read succeeds");
    assert_eq!(read_delta(&before, &storage.stats())[3..], [1, 0]);
}

#[test]
fn amplification_is_a_ratio_of_the_counted_bytes() {
    let mut stats = StorageStats::default();
    stats.user_bytes = 200;
    stats.levels[0].bytes_written = 100;
    stats.levels[2].bytes_written = 200;
    assert_eq!(stats.write_amplification(), Some(1.5));
    // No level holds a file yet.
    assert_eq!(stats.space_amplification(), None);
    stats.levels[0] = level(1, 50, 0, 0, 100);
    stats.levels[2] = level(2, 100, 1, 0, 200);
    stats.levels[4] = level(1, 200, 1, 0, 0);
    assert_eq!(stats.space_amplification(), Some(350.0 / 200.0));
    stats.user_bytes = 0;
    assert_eq!(stats.write_amplification(), None);
}
