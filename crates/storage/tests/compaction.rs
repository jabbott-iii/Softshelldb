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

//! Compaction through the public API: what snapshots read across a
//! compaction, in both background modes; compaction filters; and halting
//! after a failed compaction. The unit tests in `src/compaction/tests.rs`
//! cover what a compaction picks and keeps.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use softshell_core::limits::Limits;
use softshell_platform::error::VfsErrorKind;
use softshell_platform::fault::{DirProfile, FaultVfs};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{OpKind, Vfs};
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{Snapshot, Storage, StorageOptions};
use softshell_storage::error::StorageError;
use softshell_storage::iter::{Direction, KeyRange};
use softshell_storage::key::Sequence;

/// How long a test waits for a background thread before it fails.
const WAIT: Duration = Duration::from_secs(10);

/// The database's directory.
const DIR: &str = "db";

fn dir() -> &'static Path {
    Path::new(DIR)
}

/// Options with small memtables and levels, so a few commits fill several
/// files and levels, in `mode`.
fn small(mode: BackgroundMode) -> StorageOptions {
    let mut options = StorageOptions::default();
    options.background = mode;
    options.memtable_bytes = 512;
    options.target_file_bytes = 1024;
    options.l1_target_bytes = NonZeroU64::new(4096).expect("4096 isn't 0");
    options.l0_compaction_trigger = NonZeroUsize::new(2).expect("2 isn't 0");
    options
}

fn open(vfs: &Arc<impl Vfs>, options: StorageOptions) -> Storage {
    let vfs: Arc<dyn Vfs> = vfs.clone();
    Storage::open(vfs, dir(), options).expect("the database opens")
}

/// Commits `ops`, puts and deletes, as one batch, and returns its last
/// sequence number.
fn commit(storage: &Storage, ops: &[(&str, Option<&str>)]) -> Result<Sequence, StorageError> {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for (key, value) in ops {
        match value {
            Some(value) => batch.put(key.as_bytes(), value.as_bytes()),
            None => batch.delete(key.as_bytes()),
        }
        .expect("short keys and values fit the default limits");
    }
    storage.write(batch, SyncPolicy::Always)
}

/// Every key and value `at` reads, in order.
fn everything(storage: &Storage, at: &Snapshot) -> Vec<(String, String)> {
    storage
        .iter(KeyRange::all(), at, Direction::Forward)
        .expect("the iterator opens")
        .map(|item| {
            let (key, value) = item.expect("each version reads");
            (
                String::from_utf8(key).expect("the test's keys are UTF-8"),
                String::from_utf8(value).expect("the test's values are UTF-8"),
            )
        })
        .collect()
}

/// The SST files in the database directory.
fn tables(vfs: &dyn Vfs) -> BTreeSet<String> {
    vfs.list_dir(dir())
        .expect("the directory lists")
        .into_iter()
        .map(|name| name.into_string().expect("the engine's names are UTF-8"))
        .filter(|name| name.ends_with(".sst"))
        .collect()
}

/// Writes one commit for each of `rounds`: round `n` deletes key
/// `k<n % 20>` when `n % 7 == 3`, and otherwise puts a 100-byte value made
/// from `n`.
fn churn(storage: &Storage, rounds: std::ops::Range<u32>) {
    for round in rounds {
        let key = format!("k{:02}", round % 20);
        let value = format!("{round:0>100}");
        let ops: &[(&str, Option<&str>)] = if round % 7 == 3 {
            &[(&key, None)]
        } else {
            &[(&key, Some(&value))]
        };
        commit(storage, ops).expect("the commit succeeds");
    }
}

/// The keys and values that rounds `rounds` of [`churn`] leave, when they
/// follow rounds that wrote no other key.
fn latest(rounds: std::ops::Range<u32>) -> Vec<(String, String)> {
    let mut state = BTreeMap::new();
    for round in rounds {
        let key = format!("k{:02}", round % 20);
        if round % 7 == 3 {
            state.remove(&key);
        } else {
            state.insert(key, format!("{round:0>100}"));
        }
    }
    state.into_iter().collect()
}

#[track_caller]
fn assert_halted<T: std::fmt::Debug>(result: Result<T, StorageError>) {
    assert!(
        matches!(result, Err(StorageError::Halted)),
        "expected `Halted`, got {result:?}"
    );
}

#[track_caller]
fn assert_io<T: std::fmt::Debug>(result: Result<T, StorageError>, op: OpKind) {
    match result {
        Err(StorageError::Io(error)) => assert_eq!(
            (error.op(), error.kind()),
            (op, VfsErrorKind::Io(io::ErrorKind::Other))
        ),
        other => panic!("expected an I/O error from {op:?}, got {other:?}"),
    }
}

#[test]
fn a_snapshot_reads_the_same_before_and_after_a_compaction() {
    for mode in [BackgroundMode::Inline, BackgroundMode::Threads] {
        let vfs = Arc::new(MemVfs::new());
        let storage = open(&vfs, small(mode));
        churn(&storage, 0..40);
        let before = storage.snapshot();
        let seen = everything(&storage, &before);
        let gets: Vec<Option<Vec<u8>>> = (0..20)
            .map(|n| storage.get(format!("k{n:02}").as_bytes(), &before).unwrap())
            .collect();
        let files = tables(&*vfs);

        churn(&storage, 40..80);
        storage.compact_range(KeyRange::all()).unwrap();
        if mode == BackgroundMode::Inline {
            // Inline work deletes each replaced file before the commit
            // returns, so every file here when `before` was taken is one it
            // may read, and it keeps them all.
            assert!(files.is_subset(&tables(&*vfs)), "{mode:?}");
        }

        assert_eq!(everything(&storage, &before), seen, "{mode:?}");
        let gets_after: Vec<Option<Vec<u8>>> = (0..20)
            .map(|n| storage.get(format!("k{n:02}").as_bytes(), &before).unwrap())
            .collect();
        assert_eq!(gets_after, gets, "{mode:?}");
        // The latest state holds the last round that wrote each key: one of
        // rounds 60–79, of which 66 and 73 deleted their keys.
        let expected = latest(60..80);
        assert_eq!(
            everything(&storage, &storage.snapshot()),
            expected,
            "{mode:?}"
        );

        // Once the old snapshot is gone, closing deletes the files that
        // compactions replaced.
        drop(before);
        storage.close().unwrap();
        let left = tables(&*vfs);
        assert!(
            files.difference(&left).next().is_some(),
            "{mode:?}: every file from {files:?} is still here"
        );

        // A reopen reads the same.
        let storage = open(&vfs, small(mode));
        assert_eq!(
            everything(&storage, &storage.snapshot()),
            expected,
            "{mode:?}"
        );
        storage.close().unwrap();
    }
}

#[test]
fn compacting_a_range_no_file_holds_changes_nothing() {
    let vfs = Arc::new(MemVfs::new());
    let mut options = small(BackgroundMode::Inline);
    options.l0_compaction_trigger = NonZeroUsize::new(100).expect("100 isn't 0");
    let storage = open(&vfs, options);
    commit(&storage, &[("m", Some("1"))]).unwrap();
    storage.flush().unwrap();
    let files = tables(&*vfs);
    storage
        .compact_range(KeyRange::prefix(b"z"))
        .expect("there's nothing to compact");
    assert_eq!(tables(&*vfs), files);
    storage.compact_range(KeyRange::all()).unwrap();
    assert_ne!(tables(&*vfs), files);
    storage.close().unwrap();
}

#[test]
fn a_filter_drops_a_prefix_only_once_no_snapshot_predates_the_drop() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, small(BackgroundMode::Inline));
    commit(
        &storage,
        &[("a:1", Some("x")), ("a:2", Some("y")), ("b:1", Some("z"))],
    )
    .unwrap();
    let old = storage.snapshot();
    // The commit that drops `a:`, as `softshell-txn` would record it.
    let dropped_at = commit(&storage, &[("meta", Some("a: dropped"))]).unwrap();
    storage.add_compaction_filter(b"a:", dropped_at);
    // A key written under the prefix after the drop is kept.
    commit(&storage, &[("a:3", Some("new"))]).unwrap();

    storage.compact_range(KeyRange::all()).unwrap();
    let held = vec![
        ("a:1".to_owned(), "x".to_owned()),
        ("a:2".to_owned(), "y".to_owned()),
        ("b:1".to_owned(), "z".to_owned()),
    ];
    assert_eq!(everything(&storage, &old), held);
    // The old snapshot holds the filter back, so a new one reads the keys.
    assert_eq!(
        storage.get(b"a:1", &storage.snapshot()).unwrap(),
        Some(b"x".to_vec())
    );

    drop(old);
    storage.compact_range(KeyRange::all()).unwrap();
    assert_eq!(
        everything(&storage, &storage.snapshot()),
        [
            ("a:3".to_owned(), "new".to_owned()),
            ("b:1".to_owned(), "z".to_owned()),
            ("meta".to_owned(), "a: dropped".to_owned()),
        ]
    );
    storage.close().unwrap();
}

#[test]
fn a_file_a_filter_made_dead_is_deleted_without_being_read() {
    for by_range in [false, true] {
        let vfs = Arc::new(MemVfs::new());
        let mut options = small(BackgroundMode::Inline);
        options.l0_compaction_trigger = NonZeroUsize::new(100).expect("100 isn't 0");
        let storage = open(&vfs, options);
        commit(&storage, &[("a:1", Some("x")), ("a:2", Some("y"))]).unwrap();
        storage.flush().unwrap();
        let dead = tables(&*vfs);
        commit(&storage, &[("b:1", Some("z"))]).unwrap();
        storage.flush().unwrap();
        let dropped_at = commit(&storage, &[("meta", Some("a: dropped"))]).unwrap();

        // Replace the file that holds only `a:` keys with bytes that don't
        // parse, so a compaction that read it would fail.
        let [name] = dead.iter().collect::<Vec<_>>()[..] else {
            panic!("expected one file, got {dead:?}");
        };
        let path = dir().join(name);
        vfs.remove(&path).unwrap();
        let mut file = vfs.create_new(&path).unwrap();
        file.append(&[0xAB; 64]).unwrap();
        file.sync_data().unwrap();
        drop(file);

        storage.add_compaction_filter(b"a:", dropped_at);
        if by_range {
            storage.compact_range(KeyRange::all()).unwrap();
        } else {
            // Inline work after the next commit removes the file.
            commit(&storage, &[("c", Some("w"))]).unwrap();
        }
        assert!(
            !tables(&*vfs).contains(name),
            "by_range {by_range}: {name} is still there"
        );
        let at = storage.snapshot();
        assert_eq!(storage.get(b"a:1", &at).unwrap(), None);
        assert_eq!(storage.get(b"b:1", &at).unwrap(), Some(b"z".to_vec()));
        drop(at);
        storage.close().unwrap();
    }
}

#[test]
fn removing_a_filter_keeps_the_keys() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, small(BackgroundMode::Inline));
    commit(&storage, &[("a:1", Some("x"))]).unwrap();
    let dropped_at = commit(&storage, &[("meta", Some("a: dropped"))]).unwrap();
    assert!(!storage.remove_compaction_filter(b"a:"));
    storage.add_compaction_filter(b"a:", dropped_at);
    assert!(storage.remove_compaction_filter(b"a:"));
    assert!(!storage.remove_compaction_filter(b"a:"));
    storage.compact_range(KeyRange::all()).unwrap();
    assert_eq!(
        storage.get(b"a:1", &storage.snapshot()).unwrap(),
        Some(b"x".to_vec())
    );
    storage.close().unwrap();
}

#[test]
fn a_later_filter_for_a_prefix_replaces_the_earlier_one() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, small(BackgroundMode::Inline));
    let first = commit(&storage, &[("a:1", Some("x"))]).unwrap();
    commit(&storage, &[("a:2", Some("y"))]).unwrap();
    let second = commit(&storage, &[("meta", Some("a: dropped"))]).unwrap();
    // The first filter drops only what came before `a:1`, which is
    // nothing; the second drops both keys.
    storage.add_compaction_filter(b"a:", first);
    storage.compact_range(KeyRange::all()).unwrap();
    assert_eq!(everything(&storage, &storage.snapshot()).len(), 3);
    storage.add_compaction_filter(b"a:", second);
    storage.compact_range(KeyRange::all()).unwrap();
    assert_eq!(
        everything(&storage, &storage.snapshot()),
        [("meta".to_owned(), "a: dropped".to_owned())]
    );
    storage.close().unwrap();
}

/// A `Storage` over a `FaultVfs`, with no compaction until `compact_range`
/// or until level 0 holds `trigger` files, one flushed file, and one commit
/// in the memtable, and what it reads.
fn two_files(trigger: usize) -> (Arc<FaultVfs>, Storage, Vec<(String, String)>) {
    let vfs = Arc::new(FaultVfs::new(MemVfs::new(), DirProfile::Unix));
    let mut options = small(BackgroundMode::Inline);
    options.l0_compaction_trigger = NonZeroUsize::new(trigger).expect("the trigger isn't 0");
    let storage = open(&vfs, options);
    commit(&storage, &[("a", Some("1")), ("b", Some("2"))]).expect("the first commit succeeds");
    storage.flush().expect("the flush succeeds");
    commit(&storage, &[("a", Some("3")), ("c", Some("4"))]).expect("the second commit succeeds");
    let model = vec![
        ("a".to_owned(), "3".to_owned()),
        ("b".to_owned(), "2".to_owned()),
        ("c".to_owned(), "4".to_owned()),
    ];
    (vfs, storage, model)
}

#[test]
fn halt_on_compaction_error() {
    // The compaction's SST sync, its SST rename, and its manifest sync.
    for (op, nth) in [
        (OpKind::SyncData, 1),
        (OpKind::RenameDurable, 1),
        (OpKind::SyncData, 2),
    ] {
        let (vfs, storage, model) = two_files(100);
        storage.flush().unwrap();
        vfs.fail_at(op, nth, io::ErrorKind::Other);
        assert_io(storage.compact_range(KeyRange::all()), op);

        // Every later write is refused, and compactions too; reads go on.
        assert_halted(commit(&storage, &[("d", Some("5"))]));
        assert_halted(storage.compact_range(KeyRange::all()));
        assert_halted(storage.flush());
        assert_eq!(
            everything(&storage, &storage.snapshot()),
            model,
            "{op:?} {nth}"
        );
        assert_halted(storage.close());

        // Reopening recovers every commit, and empties `tmp/`.
        let storage = open(&vfs, small(BackgroundMode::Inline));
        assert_eq!(
            everything(&storage, &storage.snapshot()),
            model,
            "{op:?} {nth}"
        );
        assert_eq!(
            vfs.list_dir(&dir().join("tmp")).unwrap(),
            Vec::<std::ffi::OsString>::new()
        );
        commit(&storage, &[("d", Some("5"))]).unwrap();
        storage.close().unwrap();
    }
}

#[test]
fn halt_on_an_inline_compaction_error() {
    // Level 0 reaches the trigger of 2 at the flush, which takes the first
    // rename, and the compaction that follows on the same thread fails at
    // the second.
    let (vfs, storage, model) = two_files(2);
    vfs.fail_at(OpKind::RenameDurable, 2, io::ErrorKind::Other);
    assert_io(storage.flush(), OpKind::RenameDurable);
    assert_halted(commit(&storage, &[("d", Some("5"))]));
    assert_eq!(everything(&storage, &storage.snapshot()), model);
    assert_halted(storage.close());
    let storage = open(&vfs, small(BackgroundMode::Inline));
    assert_eq!(everything(&storage, &storage.snapshot()), model);
    storage.close().unwrap();
}

#[test]
fn a_failed_background_compaction_halts_writes() {
    let vfs = Arc::new(FaultVfs::new(MemVfs::new(), DirProfile::Unix));
    let storage = open(&vfs, small(BackgroundMode::Threads));
    commit(&storage, &[("a", Some("1")), ("b", Some("2"))]).unwrap();
    storage.flush().unwrap();
    commit(&storage, &[("a", Some("3"))]).unwrap();
    // The flush takes the first rename, and the compaction that level 0's
    // two files start takes the second.
    vfs.fail_at(OpKind::RenameDurable, 2, io::ErrorKind::Other);
    storage.flush().unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        match storage.flush() {
            Ok(()) => assert!(
                Instant::now() < deadline,
                "the failed compaction never halted writes"
            ),
            Err(StorageError::Halted) => break,
            Err(other) => panic!("expected `Halted`, got {other:?}"),
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert_halted(commit(&storage, &[("c", Some("4"))]));
    assert_eq!(
        storage.get(b"a", &storage.snapshot()).unwrap(),
        Some(b"3".to_vec())
    );
    assert_halted(storage.close());
    let storage = open(&vfs, small(BackgroundMode::Threads));
    assert_eq!(
        everything(&storage, &storage.snapshot()),
        [
            ("a".to_owned(), "3".to_owned()),
            ("b".to_owned(), "2".to_owned())
        ]
    );
    storage.close().unwrap();
}
