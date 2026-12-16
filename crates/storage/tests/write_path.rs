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

//! The write path through the public API: sequence numbers, group commit,
//! when a commit becomes visible under each sync policy, the WAL syncer,
//! halting after a failed write or sync, and what a crash leaves in the
//! WAL. A `FaultVfs` holds syncs open, fails them, and crashes.

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use softshell_codec::framing::{FilePosition, Reader};
use softshell_core::limits::Limits;
use softshell_platform::error::VfsErrorKind;
use softshell_platform::fault::{DirProfile, FaultVfs, Tear};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{OpKind, Vfs};
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{Storage, StorageOptions};
use softshell_storage::error::{InvalidInput, Measure, StorageError};
use softshell_storage::key::Sequence;
use softshell_storage::wal::{Replayer, SegmentHeader};

/// How long a test waits for another thread before it fails.
const WAIT: Duration = Duration::from_secs(10);

/// The database's directory.
const DIR: &str = "db";

/// A `Storage` over a `FaultVfs` over a `MemVfs`, and the `FaultVfs`.
fn open() -> (Arc<FaultVfs>, Arc<Storage>) {
    open_with(StorageOptions::default())
}

/// A `Storage` under `options` over a `FaultVfs` over a `MemVfs`, and the
/// `FaultVfs`.
fn open_with(options: StorageOptions) -> (Arc<FaultVfs>, Arc<Storage>) {
    let vfs = Arc::new(FaultVfs::new(MemVfs::new(), DirProfile::Unix));
    let storage =
        Storage::open(vfs.clone(), Path::new(DIR), options).expect("a new database opens");
    (vfs, Arc::new(storage))
}

/// A batch of one put of `key`.
fn put(key: &str) -> WriteBatch {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    batch
        .put(key.as_bytes(), b"value")
        .expect("a short key and value fit the default limits");
    batch
}

/// The bytes of the value in each [`large_put`]. Seventeen such commits
/// write about 1,020,000 bytes to the WAL, under the 1 MiB after which the
/// WAL syncer syncs, and the 18th takes it past.
const LARGE_VALUE_BYTES: usize = 60_000;

/// A batch of one put of `key` with a value of [`LARGE_VALUE_BYTES`].
fn large_put(key: &str) -> WriteBatch {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    batch
        .put(key.as_bytes(), &[7; LARGE_VALUE_BYTES])
        .expect("a 60,000-byte value fits the default limits");
    batch
}

/// The keys of 18 [`large_put`] commits: `k00` to `k17`.
fn large_keys() -> Vec<String> {
    (0..18).map(|n| format!("k{n:02}")).collect()
}

/// Writes `batch` under `sync` on a new thread.
fn write_on_a_thread(
    storage: &Arc<Storage>,
    batch: WriteBatch,
    sync: SyncPolicy,
) -> thread::JoinHandle<Result<Sequence, StorageError>> {
    let storage = Arc::clone(storage);
    thread::spawn(move || storage.write(batch, sync))
}

/// Appends `batch` under `sync` on a new thread, sends on `appended` once
/// the append has returned, then waits on the ticket.
fn append_then_wait_on_a_thread(
    storage: &Arc<Storage>,
    batch: WriteBatch,
    sync: SyncPolicy,
    appended: &mpsc::Sender<()>,
) -> thread::JoinHandle<Result<Sequence, StorageError>> {
    let storage = Arc::clone(storage);
    let appended = appended.clone();
    thread::spawn(move || {
        let ticket = storage.append(batch, sync)?;
        appended.send(()).expect("the test waits for every append");
        ticket.wait()
    })
}

/// Closes the storage once every other holder of it is gone.
fn close(storage: Arc<Storage>) -> Result<(), StorageError> {
    Arc::try_unwrap(storage)
        .expect("the test joined every thread that shared the storage")
        .close()
}

/// The first sequence number and the keys of each batch that WAL segment 1
/// holds now.
fn replayed(vfs: &dyn Vfs) -> Vec<(u64, Vec<Vec<u8>>)> {
    let dir = Path::new(DIR);
    let path = dir.join("000001.wal");
    let file = vfs.open_read(&path).expect("segment 1 exists");
    let len = usize::try_from(file.len()).expect("a segment fits in memory");
    let mut bytes = vec![0; len];
    file.read_exact_at(0, &mut bytes)
        .expect("the segment reads");
    let header = Reader::new(&bytes, FilePosition::Last)
        .next()
        .expect("the segment has a record")
        .expect("its header record is whole");
    let database = SegmentHeader::decode(&header)
        .expect("the header decodes")
        .database;

    let mut replayer = Replayer::new(database, Sequence::ZERO, Limits::default());
    let mut batches = Vec::new();
    replayer
        .replay(vfs, dir, &BTreeSet::from([1]), |first, batch| {
            let keys = batch.iter().map(|op| op.key().to_vec()).collect();
            batches.push((first.get(), keys));
            Ok(())
        })
        .expect("the segment replays");
    batches
}

fn keys(keys: &[&str]) -> Vec<Vec<u8>> {
    keys.iter().map(|key| key.as_bytes().to_vec()).collect()
}

#[track_caller]
fn assert_io(result: Result<Sequence, StorageError>, op: OpKind, kind: io::ErrorKind) {
    match result {
        Err(StorageError::Io(error)) => {
            assert_eq!((error.op(), error.kind()), (op, VfsErrorKind::Io(kind)));
        }
        other => panic!("expected an I/O error from {op:?}, got {other:?}"),
    }
}

#[track_caller]
fn assert_halted<T: std::fmt::Debug>(result: Result<T, StorageError>) {
    assert!(
        matches!(result, Err(StorageError::Halted)),
        "expected `Halted`, got {result:?}"
    );
}

#[test]
fn visibility_after_sync() {
    let (vfs, storage) = open();
    let hold = vfs.hold_sync(1);
    let writer = write_on_a_thread(&storage, put("tide"), SyncPolicy::Always);
    assert!(hold.wait_reached(WAIT));

    // The commit is in the WAL and the writer's view, but its sync hasn't
    // returned, so a reader on another thread doesn't see it.
    assert_eq!(storage.writer_view().sequence().get(), 1);
    let reader = Arc::clone(&storage);
    let seen = thread::spawn(move || reader.snapshot().sequence());
    assert_eq!(seen.join().unwrap(), Sequence::ZERO);

    hold.release();
    assert_eq!(writer.join().unwrap().unwrap().get(), 1);
    let reader = Arc::clone(&storage);
    let seen = thread::spawn(move || reader.snapshot().sequence());
    assert_eq!(seen.join().unwrap().get(), 1);
    close(storage).unwrap();
}

#[test]
fn group_commit_shares_syncs() {
    let (vfs, storage) = open();
    let hold = vfs.hold_sync(1);
    let first = write_on_a_thread(&storage, put("k0"), SyncPolicy::Always);
    assert!(hold.wait_reached(WAIT));
    // The held sync counted when it was made.
    let before = vfs.op_count();

    // Fifteen more commits append while the first one's sync is held.
    let (appended, appends) = mpsc::channel();
    let others: Vec<_> = (1..16)
        .map(|i| {
            let batch = put(&format!("k{i}"));
            append_then_wait_on_a_thread(&storage, batch, SyncPolicy::Always, &appended)
        })
        .collect();
    for _ in 1..16 {
        appends.recv_timeout(WAIT).unwrap();
    }
    assert_eq!(storage.writer_view().sequence().get(), 16);
    assert_eq!(storage.snapshot().sequence(), Sequence::ZERO);

    hold.release();
    assert_eq!(first.join().unwrap().unwrap().get(), 1);
    let mut lasts: Vec<u64> = others
        .into_iter()
        .map(|other| other.join().unwrap().unwrap().get())
        .collect();
    lasts.sort_unstable();
    assert_eq!(lasts, (2..=16).collect::<Vec<_>>());
    assert_eq!(storage.snapshot().sequence().get(), 16);
    // Since the held sync: the 15 appends and one sync, so 2 syncs served
    // the 16 commits.
    assert_eq!(vfs.op_count() - before, 15 + 1);
    close(storage).unwrap();
    assert_eq!(vfs.op_count() - before, 15 + 1, "close synced again");
}

#[test]
fn halt_on_sync_error() {
    let (vfs, storage) = open();
    assert_eq!(
        storage.write(put("a"), SyncPolicy::Always).unwrap().get(),
        1
    );

    vfs.fail_at(OpKind::SyncData, 1, io::ErrorKind::Other);
    let hold = vfs.hold_sync(1);
    let leader = write_on_a_thread(&storage, put("b"), SyncPolicy::Always);
    assert!(hold.wait_reached(WAIT));
    // Three more commits wait on the sync that fails.
    let (appended, appends) = mpsc::channel();
    let waiters: Vec<_> = ["c", "d", "e"]
        .into_iter()
        .map(|key| append_then_wait_on_a_thread(&storage, put(key), SyncPolicy::Always, &appended))
        .collect();
    for _ in 0..3 {
        appends.recv_timeout(WAIT).unwrap();
    }
    hold.release();

    // The commit that hit the failure gets the I/O error, and the others
    // `Halted`.
    assert_io(
        leader.join().unwrap(),
        OpKind::SyncData,
        io::ErrorKind::Other,
    );
    for waiter in waiters {
        assert_halted(waiter.join().unwrap());
    }
    // Every later write is refused, under every policy, and appends
    // nothing.
    let before = vfs.op_count();
    assert_halted(storage.write(put("f"), SyncPolicy::Always));
    assert_halted(storage.append(put("g"), SyncPolicy::Never));
    assert_halted(storage.append(put("h"), SyncPolicy::Interval(Duration::from_millis(1))));
    assert_eq!(vfs.op_count(), before);
    assert_eq!(storage.writer_view().sequence().get(), 5);
    // Reads go on: the snapshot holds the first commit, and nothing after.
    assert_eq!(storage.snapshot().sequence().get(), 1);
    // Closing doesn't retry the sync.
    assert_halted(close(storage));
    assert_eq!(vfs.op_count(), before);

    // Only the acknowledged commit is durable.
    vfs.crash(Tear::DropAll).unwrap();
    assert_eq!(replayed(&*vfs), [(1, keys(&["a"]))]);
}

#[test]
fn halt_on_wal_write_error() {
    let (vfs, storage) = open();
    vfs.fail_at(OpKind::Append, 1, io::ErrorKind::StorageFull);
    assert_io(
        storage.write(put("a"), SyncPolicy::Always),
        OpKind::Append,
        io::ErrorKind::StorageFull,
    );
    assert_halted(storage.write(put("b"), SyncPolicy::Never));
    assert_eq!(storage.writer_view().sequence(), Sequence::ZERO);
    assert_eq!(storage.snapshot().sequence(), Sequence::ZERO);
    assert_halted(close(storage));
}

#[test]
fn halt_on_an_interval_sync_error() {
    let (vfs, storage) = open();
    vfs.fail_at(OpKind::SyncData, 1, io::ErrorKind::Other);
    let hold = vfs.hold_sync(1);
    // An `Interval` commit is durable, and visible, once written.
    let interval = SyncPolicy::Interval(Duration::from_millis(1));
    assert_eq!(storage.write(put("a"), interval).unwrap().get(), 1);
    assert_eq!(storage.snapshot().sequence().get(), 1);

    // The syncer's sync fails, with no caller to tell but later writes.
    assert!(hold.wait_reached(WAIT));
    hold.release();
    assert_halted(storage.write(put("b"), SyncPolicy::Always));
    assert_eq!(storage.snapshot().sequence().get(), 1);
    assert_halted(close(storage));
}

#[test]
fn the_syncer_syncs_interval_commits_within_their_interval() {
    let (vfs, storage) = open();
    let hold = vfs.hold_sync(1);
    let interval = SyncPolicy::Interval(Duration::from_millis(10));
    assert_eq!(storage.write(put("a"), interval).unwrap().get(), 1);
    let before = vfs.op_count();
    assert!(hold.wait_reached(WAIT));
    hold.release();

    // Closing waits for the syncer, which synced the commit, so close has
    // nothing left to sync.
    close(storage).unwrap();
    assert_eq!(vfs.op_count() - before, 1);
    vfs.crash(Tear::DropAll).unwrap();
    assert_eq!(replayed(&*vfs), [(1, keys(&["a"]))]);
}

#[test]
fn an_interval_too_long_for_the_clock_never_fires() {
    let (vfs, storage) = open();
    let hold = vfs.hold_sync(1);
    let interval = SyncPolicy::Interval(Duration::MAX);
    assert_eq!(storage.write(put("a"), interval).unwrap().get(), 1);
    assert!(!hold.wait_reached(Duration::from_millis(100)));
    hold.release();
    // Close syncs it.
    let before = vfs.op_count();
    close(storage).unwrap();
    assert_eq!(vfs.op_count() - before, 1);
}

#[test]
fn the_syncer_syncs_the_wal_once_a_mib_is_unsynced() {
    let (vfs, storage) = open();
    let hold = vfs.hold_sync(1);
    let names = large_keys();
    let (under, past) = names.split_at(17);
    for (n, key) in (1..).zip(under) {
        assert_eq!(
            storage
                .write(large_put(key), SyncPolicy::Never)
                .unwrap()
                .get(),
            n
        );
    }
    // Under 1 MiB unsynced, nothing syncs.
    assert!(!hold.wait_reached(Duration::from_millis(100)));
    let before = vfs.op_count();
    let last = storage.write(large_put(&past[0]), SyncPolicy::Never);
    assert_eq!(last.unwrap().get(), 18);
    // Past it, the syncer syncs, though no commit waits for a sync.
    assert!(hold.wait_reached(WAIT));
    hold.release();

    // The last write's append and the syncer's sync. Closing waits for
    // that sync, which covered every commit, so close has nothing left to
    // sync.
    close(storage).unwrap();
    assert_eq!(vfs.op_count() - before, 2);
    vfs.crash(Tear::DropAll).unwrap();
    let expected: Vec<_> = (1..)
        .zip(&names)
        .map(|(n, key)| (n, keys(&[key.as_str()])))
        .collect();
    assert_eq!(replayed(&*vfs), expected);
}

#[test]
fn inline_background_work_leaves_never_commits_unsynced_until_close() {
    let mut options = StorageOptions::default();
    options.background = BackgroundMode::Inline;
    let (vfs, storage) = open_with(options);
    let hold = vfs.hold_sync(1);
    for (n, key) in (1..).zip(large_keys()) {
        assert_eq!(
            storage
                .write(large_put(&key), SyncPolicy::Never)
                .unwrap()
                .get(),
            n
        );
    }
    // Past 1 MiB unsynced, nothing syncs: no thread syncs in the
    // background under `BackgroundMode::Inline`.
    assert!(!hold.wait_reached(Duration::from_millis(100)));
    hold.release();
    // Close syncs every commit.
    let before = vfs.op_count();
    close(storage).unwrap();
    assert_eq!(vfs.op_count() - before, 1);
}

#[test]
fn later_commits_wait_for_an_earlier_always_commit() {
    let (vfs, storage) = open();
    let hold = vfs.hold_sync(1);
    let first = write_on_a_thread(&storage, put("a"), SyncPolicy::Always);
    assert!(hold.wait_reached(WAIT));

    // These reach their durability points when written, but become
    // visible only after the commit before them.
    let interval = storage
        .append(put("b"), SyncPolicy::Interval(Duration::from_secs(3600)))
        .unwrap();
    let never = storage.append(put("c"), SyncPolicy::Never).unwrap();
    assert_eq!(
        format!("{never:?}"),
        "CommitTicket { last: Sequence(3), .. }"
    );
    assert_eq!(storage.writer_view().sequence().get(), 3);
    assert_eq!(storage.snapshot().sequence(), Sequence::ZERO);

    hold.release();
    assert_eq!(first.join().unwrap().unwrap().get(), 1);
    assert_eq!(interval.wait().unwrap().get(), 2);
    assert_eq!(never.wait().unwrap().get(), 3);
    assert_eq!(storage.snapshot().sequence().get(), 3);
    close(storage).unwrap();
}

#[test]
fn a_dropped_ticket_is_served_by_the_next_waiter() {
    let (_vfs, storage) = open();
    drop(storage.append(put("a"), SyncPolicy::Always).unwrap());
    assert_eq!(storage.snapshot().sequence(), Sequence::ZERO);
    // A `Never` commit behind it leads the sync it needs to become visible.
    assert_eq!(storage.write(put("b"), SyncPolicy::Never).unwrap().get(), 2);
    assert_eq!(storage.snapshot().sequence().get(), 2);
    close(storage).unwrap();
}

#[test]
fn close_and_drop_sync_never_commits() {
    for close_it in [true, false] {
        let (vfs, storage) = open();
        assert_eq!(storage.write(put("a"), SyncPolicy::Never).unwrap().get(), 1);
        assert_eq!(storage.write(put("b"), SyncPolicy::Never).unwrap().get(), 2);
        assert_eq!(storage.snapshot().sequence().get(), 2);
        let before = vfs.op_count();
        if close_it {
            close(storage).unwrap();
        } else {
            drop(storage);
        }
        assert_eq!(vfs.op_count() - before, 1);
        vfs.crash(Tear::DropAll).unwrap();
        assert_eq!(replayed(&*vfs), [(1, keys(&["a"])), (2, keys(&["b"]))]);
    }
}

#[test]
fn a_crash_keeps_synced_commits_and_drops_unsynced_ones() {
    let (vfs, storage) = open();
    assert_eq!(
        storage.write(put("a"), SyncPolicy::Always).unwrap().get(),
        1
    );
    assert_eq!(storage.write(put("b"), SyncPolicy::Never).unwrap().get(), 2);
    vfs.crash(Tear::DropAll).unwrap();
    assert_eq!(replayed(&*vfs), [(1, keys(&["a"]))]);
    // The crash made the storage's handles stale, so its final sync fails.
    assert_io(
        close(storage).map(|()| Sequence::ZERO),
        OpKind::SyncData,
        io::ErrorKind::Other,
    );
}

#[test]
fn commits_take_consecutive_sequence_numbers() {
    let storage = Storage::open(
        Arc::new(MemVfs::new()),
        Path::new("parent/db"),
        StorageOptions::default(),
    )
    .unwrap();
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    batch.put(b"a", b"1").unwrap();
    batch.delete(b"b").unwrap();
    batch.put(b"a", b"2").unwrap();
    assert_eq!(storage.write(batch, SyncPolicy::Always).unwrap().get(), 3);
    let ticket = storage.append(put("c"), SyncPolicy::Always).unwrap();
    assert_eq!(
        format!("{storage:?}"),
        "Storage { visible: Sequence(3), appended: Sequence(4), .. }"
    );
    assert_eq!(ticket.wait().unwrap().get(), 4);
    assert_eq!(storage.write(put("d"), SyncPolicy::Never).unwrap().get(), 5);
    assert_eq!(storage.snapshot().sequence().get(), 5);
    storage.close().unwrap();
}

#[test]
fn invalid_commits_are_refused_and_change_nothing() {
    let vfs = Arc::new(FaultVfs::new(MemVfs::new(), DirProfile::Unix));
    let mut limits = Limits::default();
    limits.max_key_bytes = 4;
    limits.max_document_bytes = 8;
    let mut options = StorageOptions::default();
    options.limits = limits;
    let storage = Storage::open(vfs.clone(), Path::new(DIR), options).unwrap();
    let before = vfs.op_count();

    let empty = WriteBatch::new(1 << 20, &Limits::default());
    assert!(matches!(
        storage.append(empty, SyncPolicy::Always),
        Err(StorageError::InvalidInput(InvalidInput::EmptyBatch))
    ));
    assert!(matches!(
        storage.append(put("a"), SyncPolicy::Interval(Duration::ZERO)),
        Err(StorageError::InvalidInput(InvalidInput::ZeroInterval))
    ));
    // A batch made under larger limits than the storage's.
    let mut long_key = WriteBatch::new(1 << 20, &Limits::default());
    long_key.put(b"four", b"").unwrap();
    long_key.put(b"fives", b"").unwrap();
    assert!(matches!(
        storage.append(long_key, SyncPolicy::Always),
        Err(StorageError::Limit {
            what: Measure::Key,
            max: 4,
            found: 5,
            location: None
        })
    ));
    let mut long_value = WriteBatch::new(1 << 20, &Limits::default());
    long_value.delete(b"key").unwrap();
    long_value.put(b"key", b"nine byte").unwrap();
    assert!(matches!(
        storage.append(long_value, SyncPolicy::Never),
        Err(StorageError::Limit {
            what: Measure::Value,
            max: 8,
            found: 9,
            location: None
        })
    ));

    // Nothing reached the WAL, and no sequence number was used.
    assert_eq!(vfs.op_count(), before);
    assert_eq!(storage.writer_view().sequence(), Sequence::ZERO);
    let mut fits = WriteBatch::new(1 << 20, &Limits::default());
    fits.put(b"four", b"eight by").unwrap();
    assert_eq!(storage.write(fits, SyncPolicy::Always).unwrap().get(), 1);
    storage.close().unwrap();
}

#[test]
fn a_second_open_fails_with_locked() {
    let vfs = Arc::new(MemVfs::new());
    let storage = Storage::open(vfs.clone(), Path::new(DIR), StorageOptions::default()).unwrap();
    // The first open holds `LOCK` until it closes.
    match Storage::open(vfs.clone(), Path::new(DIR), StorageOptions::default()) {
        Err(StorageError::Locked(error)) => assert_eq!(
            (error.op(), error.kind(), error.path()),
            (
                OpKind::LockExclusive,
                VfsErrorKind::Locked,
                Path::new("db/LOCK")
            )
        ),
        other => panic!("expected `Locked`, got {other:?}"),
    }
    storage.close().unwrap();
    // Once it is closed, the database opens again.
    Storage::open(vfs, Path::new(DIR), StorageOptions::default())
        .unwrap()
        .close()
        .unwrap();
}

#[test]
fn storage_and_tickets_cross_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    fn assert_send<T: Send>() {}
    assert_send_sync::<Storage>();
    assert_send::<softshell_storage::commit::CommitTicket>();
}
