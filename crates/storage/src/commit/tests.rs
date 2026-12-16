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

use std::path::Path;

use softshell_core::id::Id;
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::Vfs;

use super::*;
use crate::cache::Caches;
use crate::compaction::Settings;
use crate::db::StorageOptions;
use crate::manifest::{ManifestWriter, ROTATE_BYTES};
use crate::memtable::Entry;
use crate::version::VersionSet;

fn seq(n: u64) -> Sequence {
    Sequence::new(n).unwrap()
}

/// Commit state with nothing appended, no WAL handle to sync, and no syncs
/// by bytes, as under `BackgroundMode::Inline`.
fn progress() -> Progress {
    Progress {
        sync_file: None,
        appended: Sequence::ZERO,
        synced: Sequence::ZERO,
        visible: Sequence::ZERO,
        pending: VecDeque::new(),
        interval_last: Sequence::ZERO,
        deadline: None,
        bytes_per_sync: None,
        appended_bytes: 0,
        synced_bytes: 0,
        halted: false,
        stopping: false,
        counts: CommitCounts::default(),
    }
}

fn later(now: Instant, by: Duration) -> Instant {
    now.checked_add(by).unwrap()
}

/// Commit state over a new WAL segment, segment 1, in a `MemVfs`, with a
/// memtable that never switches.
fn shared() -> Arc<Shared> {
    shared_with(BackgroundMode::Threads)
}

/// [`shared`] under `background`. No background thread starts; under
/// `BackgroundMode::Inline`, an append would flush and compact on its own
/// thread.
fn shared_with(background: BackgroundMode) -> Arc<Shared> {
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let dir = Path::new("db");
    vfs.create_dir_all(dir).unwrap();
    let database = Id::from_u128(1);
    let mut versions = VersionSet::new();
    let segment = versions.take_file_number();
    let manifest =
        ManifestWriter::create(&*vfs, dir, versions.take_file_number(), database, &versions)
            .unwrap();
    let header = SegmentHeader {
        database,
        number: segment,
    };
    let wal = SegmentWriter::create(&*vfs, dir, header).unwrap();
    let sync_file = vfs.open_append(wal.path()).unwrap();
    let tree = Tree::new(
        Arc::clone(&vfs),
        dir,
        database,
        Limits::default(),
        versions,
        manifest,
        segment,
        ROTATE_BYTES,
        Settings::from_options(&StorageOptions::default()),
        Caches::from_options(&StorageOptions::default()),
    );
    let options = StorageOptions {
        memtable_bytes: usize::MAX,
        compaction_threads: NonZeroUsize::MIN,
        background,
        ..StorageOptions::default()
    };
    Arc::new(Shared::new(tree, wal, sync_file, Sequence::ZERO, &options))
}

fn put(key: &[u8], value: &[u8]) -> WriteBatch {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    batch.put(key, value).unwrap();
    batch
}

fn version(entry: Option<Entry<'_>>) -> Option<(u64, Option<Vec<u8>>)> {
    entry.map(|entry| (entry.sequence().get(), entry.value().map(<[u8]>::to_vec)))
}

#[test]
fn visibility_follows_commit_order_across_policies() {
    let now = Instant::now();
    let mut p = progress();
    let hour = SyncPolicy::Interval(Duration::from_secs(3600));
    // Commits that reach their durability points when appended are visible
    // at once, while nothing before them waits.
    p.register(seq(2), SyncPolicy::Never, now);
    p.register(seq(3), hour, now);
    assert_eq!((p.appended, p.visible), (seq(3), seq(3)));

    // Behind an `Always` commit, they wait for its sync.
    p.register(seq(5), SyncPolicy::Always, now);
    p.register(seq(6), SyncPolicy::Never, now);
    p.register(seq(8), SyncPolicy::Always, now);
    p.register(seq(9), hour, now);
    assert_eq!((p.appended, p.visible), (seq(9), seq(3)));

    // A sync that covers the first `Always` commit only shows it and the
    // commit behind it.
    p.synced(seq(6));
    assert_eq!((p.synced, p.visible), (seq(6), seq(6)));
    p.synced(seq(9));
    assert_eq!((p.synced, p.visible), (seq(9), seq(9)));
    assert!(p.pending.is_empty());

    // A sync that ends after a later one never moves `synced` back.
    p.synced(seq(7));
    assert_eq!((p.synced, p.visible), (seq(9), seq(9)));
}

#[test]
fn the_syncer_deadline_is_the_soonest_interval_due() {
    let now = Instant::now();
    let mut p = progress();
    let interval = |secs| SyncPolicy::Interval(Duration::from_secs(secs));

    assert!(p.register(seq(1), interval(10), now));
    assert_eq!(p.deadline, Some(later(now, Duration::from_secs(10))));
    // A later due time leaves the deadline, and a sooner one moves it.
    assert!(!p.register(seq(2), interval(20), now));
    assert_eq!(p.deadline, Some(later(now, Duration::from_secs(10))));
    assert!(p.register(seq(3), interval(1), now));
    assert_eq!(p.deadline, Some(later(now, Duration::from_secs(1))));
    // An interval too long for `Instant` sets no deadline, and the other
    // policies none at all.
    assert!(!p.register(seq(4), SyncPolicy::Interval(Duration::MAX), now));
    assert!(!p.register(seq(5), SyncPolicy::Always, now));
    assert!(!p.register(seq(6), SyncPolicy::Never, now));
    assert_eq!(p.deadline, Some(later(now, Duration::from_secs(1))));
    assert_eq!(p.interval_last, seq(4));

    // A sync clears it only once it covers the last `Interval` commit.
    p.synced(seq(3));
    assert_eq!(p.deadline, Some(later(now, Duration::from_secs(1))));
    p.synced(seq(4));
    assert_eq!(p.deadline, None);
    // With no deadline, the first `Interval` commit sets one.
    let too_long = SyncPolicy::Interval(Duration::MAX);
    assert!(!p.register(seq(7), too_long, now));
    assert_eq!(p.deadline, None);
    assert!(p.register(seq(8), interval(30), now));
    assert_eq!(p.deadline, Some(later(now, Duration::from_secs(30))));
}

#[test]
fn the_syncer_wakes_once_bytes_per_sync_are_unsynced() {
    let mut p = progress();
    p.bytes_per_sync = Some(100);
    assert!(!p.wrote(60));
    assert!(!p.bytes_due());
    // Reaching the threshold wakes the syncer once, and more bytes while
    // the sync is due don't wake it again.
    assert!(p.wrote(40));
    assert!(p.bytes_due());
    assert!(!p.wrote(60));
    assert_eq!((p.appended_bytes, p.synced_bytes), (160, 0));

    // A sync that started after the first 100 bytes leaves 60 unsynced,
    // under the threshold, so the next 40 wake the syncer again.
    p.bytes_synced(100);
    assert!(!p.bytes_due());
    assert!(p.wrote(40));
    // A sync that ends after a later one never moves `synced_bytes` back.
    p.bytes_synced(200);
    p.bytes_synced(150);
    assert_eq!(p.synced_bytes, 200);
    assert!(!p.bytes_due());
}

#[test]
fn without_bytes_per_sync_writes_never_wake_the_syncer() {
    let mut p = progress();
    assert!(!p.wrote(u64::MAX));
    assert!(!p.bytes_due());
    // The count saturates instead of wrapping.
    assert!(!p.wrote(1));
    assert_eq!(p.appended_bytes, u64::MAX);
}

#[test]
fn threads_sync_by_bytes_and_inline_does_not() {
    assert_eq!(
        lock(&shared().progress).unwrap().bytes_per_sync,
        Some(BYTES_PER_SYNC)
    );
    let inline = shared_with(BackgroundMode::Inline);
    assert_eq!(lock(&inline.progress).unwrap().bytes_per_sync, None);
}

#[test]
fn appends_count_the_wal_bytes_they_write() {
    let shared = shared();
    let before = lock(&shared.queue).unwrap().wal.offset();
    shared
        .append(&put(b"a", b"1"), SyncPolicy::Never)
        .unwrap()
        .wait()
        .unwrap();
    let after = lock(&shared.queue).unwrap().wal.offset();
    assert!(after > before);
    assert_eq!(
        lock(&shared.progress).unwrap().appended_bytes,
        after - before
    );
}

#[test]
fn appends_write_the_wal_and_the_memtable_in_commit_order() {
    let shared = shared();
    let mut two = put(b"tide", b"low");
    two.put(b"tide", b"high").unwrap();
    let first = shared.append(&two, SyncPolicy::Always).unwrap();
    let second = shared
        .append(&put(b"moon", b"full"), SyncPolicy::Never)
        .unwrap();
    assert_eq!(first.wait().unwrap(), seq(2));
    assert_eq!(second.wait().unwrap(), seq(3));

    let queue = lock(&shared.queue).unwrap();
    let memtable = &queue.memtable;
    assert_eq!(memtable.len(), 3);
    assert_eq!(
        version(memtable.get(b"tide", Sequence::MAX)),
        Some((2, Some(b"high".to_vec())))
    );
    assert_eq!(
        version(memtable.get(b"tide", seq(1))),
        Some((1, Some(b"low".to_vec())))
    );
    assert_eq!(
        version(memtable.get(b"moon", Sequence::MAX)),
        Some((3, Some(b"full".to_vec())))
    );
    assert!(format!("{:?}", queue.wal).contains("last: Some(Sequence(3))"));
}

#[test]
fn sequence_numbers_run_out_after_the_last_one() {
    let shared = shared();
    let mut two = put(b"a", b"1");
    two.put(b"b", b"2").unwrap();
    // A memtable and a queue that already hold the number before the last.
    let before_last = Sequence::new(Sequence::MAX.get() - 1).unwrap();
    let mut queue = lock(&shared.queue).unwrap();
    queue.last = queue.memtable.apply(before_last, &put(b"x", b"y")).unwrap();
    drop(queue);
    // One number is left: a batch of two doesn't fit.
    assert!(matches!(
        shared.append(&two, SyncPolicy::Always),
        Err(StorageError::InvalidInput(InvalidInput::SequenceOutOfRange { first, count: 2 }))
            if first == Sequence::MAX
    ));
    // It fits a batch of one.
    let mut queue = lock(&shared.queue).unwrap();
    queue.last = queue
        .memtable
        .apply(Sequence::MAX, &put(b"x", b"z"))
        .unwrap();
    drop(queue);
    // None is left: the error counts from the last number held.
    assert!(matches!(
        shared.append(&put(b"c", b"3"), SyncPolicy::Never),
        Err(StorageError::InvalidInput(InvalidInput::SequenceOutOfRange { first, count: 2 }))
            if first == Sequence::MAX
    ));
    // Neither reached the WAL.
    assert_eq!(shared.appended(), Sequence::ZERO);
    assert!(format!("{:?}", lock(&shared.queue).unwrap().wal).contains("last: None"));
}

#[test]
fn a_sync_falls_in_the_bucket_of_the_power_of_two_at_or_below_its_commits() {
    let cases = [
        (0, 0),
        (1, 0),
        (2, 1),
        (3, 1),
        (4, 2),
        (15, 3),
        (16, 4),
        ((1 << 15) - 1, 14),
        (1 << 15, 15),
        (u64::MAX, 15),
    ];
    for (commits, bucket) in cases {
        assert_eq!(sync_bucket(commits), bucket, "{commits} commits");
    }
}

#[test]
fn commit_counts_add_each_syncs_new_commits_to_its_bucket() {
    let mut counts = CommitCounts::default();
    let batch = put(b"key", b"value");
    for _ in 0..5 {
        counts.committed(&batch);
    }
    counts.synced(1);
    counts.synced(5);
    // A sync that covers no commit since the last still counts, in the
    // first bucket.
    counts.synced(5);
    let mut buckets = [0; SYNC_BUCKETS];
    buckets[0] = 2;
    buckets[2] = 1;
    assert_eq!(
        (
            counts.commits,
            counts.user_bytes,
            counts.wal_syncs,
            counts.commits_per_sync
        ),
        (5, 40, 3, buckets)
    );
}
