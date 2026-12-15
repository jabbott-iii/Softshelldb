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

//! `Storage::checkpoint`: a checkpoint taken while commits, flushes, and
//! compactions go on opens as a database that holds exactly the commits
//! visible when it began, with the same database ID; a commit not yet
//! visible is left out; and a destination that isn't empty, or a write
//! that fails, leaves no database behind and the source writable.

use std::collections::BTreeMap;
use std::io;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use softshell_core::limits::Limits;
use softshell_platform::fault::{DirProfile, FaultVfs};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{OpKind, Vfs};
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{Storage, StorageOptions};
use softshell_storage::error::{InvalidInput, StorageError};
use softshell_storage::iter::{Direction, KeyRange};
use softshell_storage::key::Sequence;
use softshell_storage::manifest::{CURRENT_FILE, read_identity};

const WAIT: Duration = Duration::from_secs(10);

fn source() -> &'static Path {
    Path::new("db")
}

fn copy() -> &'static Path {
    Path::new("backups/copy")
}

fn open(vfs: &Arc<impl Vfs>, dir: &Path, options: StorageOptions) -> Storage {
    let vfs: Arc<dyn Vfs> = vfs.clone();
    Storage::open(vfs, dir, options).expect("the database opens")
}

fn inline() -> StorageOptions {
    let mut options = StorageOptions::default();
    options.background = BackgroundMode::Inline;
    options
}

/// Options that switch memtables, flush, and compact often.
fn small() -> StorageOptions {
    let mut options = StorageOptions::default();
    options.memtable_bytes = 512;
    options.target_file_bytes = 1024;
    options.l1_target_bytes = NonZeroU64::new(4096).expect("4096 isn't 0");
    options.l0_compaction_trigger = NonZeroUsize::new(2).expect("2 isn't 0");
    options
}

/// One write: a put with its value, or a delete.
type Op = (String, Option<String>);

fn batch_of(ops: &[Op]) -> WriteBatch {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for (key, value) in ops {
        match value {
            Some(value) => batch.put(key.as_bytes(), value.as_bytes()),
            None => batch.delete(key.as_bytes()),
        }
        .expect("short keys and values fit the default limits");
    }
    batch
}

fn put(key: &str, value: &str) -> Op {
    (key.to_owned(), Some(value.to_owned()))
}

fn delete(key: &str) -> Op {
    (key.to_owned(), None)
}

fn commit(storage: &Storage, ops: &[Op]) -> Sequence {
    storage
        .write(batch_of(ops), SyncPolicy::Always)
        .expect("the commit succeeds")
}

/// Every key and value at the storage's visible state.
fn everything(storage: &Storage) -> BTreeMap<String, String> {
    let at = storage.snapshot();
    storage
        .iter(KeyRange::all(), &at, Direction::Forward)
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

/// The names in `dir`, sorted.
fn names(vfs: &dyn Vfs, dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = vfs
        .list_dir(dir)
        .expect("the directory lists")
        .into_iter()
        .map(|name| name.into_string().expect("the engine's names are UTF-8"))
        .collect();
    names.sort();
    names
}

#[test]
fn a_checkpoint_during_writes_holds_exactly_the_commits_visible_when_it_began() {
    let vfs = Arc::new(MemVfs::new());
    let storage = Arc::new(open(&vfs, source(), small()));
    let policies = [
        SyncPolicy::Always,
        SyncPolicy::Never,
        SyncPolicy::Interval(Duration::from_millis(1)),
        SyncPolicy::Always,
    ];
    let started = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = policies
        .into_iter()
        .enumerate()
        .map(|(writer, policy)| {
            let storage = Arc::clone(&storage);
            let started = Arc::clone(&started);
            thread::spawn(move || {
                let mut commits = Vec::new();
                for i in 0..300_u32 {
                    let mut ops = vec![put(&format!("w{writer}-{i:03}"), &format!("{i:0>40}"))];
                    if i % 5 == 4 {
                        ops.push(delete(&format!("w{writer}-{:03}", i - 1)));
                    }
                    let last = storage
                        .write(batch_of(&ops), policy)
                        .expect("the commit succeeds");
                    commits.push((last, ops));
                    if i == 50 {
                        started.store(true, Ordering::Release);
                    }
                }
                commits
            })
        })
        .collect();
    while !started.load(Ordering::Acquire) {
        thread::yield_now();
    }
    let before = storage.snapshot().sequence();
    storage.checkpoint(copy()).expect("the checkpoint succeeds");
    let after = storage.snapshot().sequence();
    let mut commits: Vec<(Sequence, Vec<Op>)> = writers
        .into_iter()
        .flat_map(|writer| writer.join().expect("a writer doesn't panic"))
        .collect();
    commits.sort_by_key(|(last, _)| *last);

    let restored = open(&vfs, copy(), inline());
    let at = restored.snapshot().sequence();
    assert!(before <= at && at <= after, "{before} <= {at} <= {after}");
    assert!(
        commits.iter().any(|(last, _)| *last == at),
        "the checkpoint's last sequence number, {at}, ends no commit"
    );
    let mut expected = BTreeMap::new();
    for (_, ops) in commits.iter().take_while(|(last, _)| *last <= at) {
        for (key, value) in ops {
            match value {
                Some(value) => expected.insert(key.clone(), value.clone()),
                None => expected.remove(key),
            };
        }
    }
    assert_eq!(everything(&restored), expected);
    let report = restored.check();
    assert!(report.is_sound(), "{report}");
    assert!(report.tables > 0, "{report}");
    restored.close().expect("the copy closes");
}

#[test]
fn a_checkpoint_leaves_out_a_commit_that_is_not_visible_yet() {
    let vfs = Arc::new(FaultVfs::new(MemVfs::new(), DirProfile::Unix));
    let storage = Arc::new(open(&vfs, source(), inline()));
    commit(&storage, &[put("early", "1")]);
    let hold = vfs.hold_sync(1);
    let late = {
        let storage = Arc::clone(&storage);
        thread::spawn(move || commit(&storage, &[put("late", "2")]))
    };
    assert!(hold.wait_reached(WAIT), "the late commit reaches its sync");
    assert_eq!(storage.writer_view().sequence().get(), 2);
    assert_eq!(storage.snapshot().sequence().get(), 1);
    storage.checkpoint(copy()).expect("the checkpoint succeeds");
    hold.release();
    assert_eq!(late.join().expect("the commit doesn't panic").get(), 2);

    let restored = open(&vfs, copy(), inline());
    assert_eq!(restored.snapshot().sequence().get(), 1);
    assert_eq!(
        everything(&restored),
        BTreeMap::from([("early".to_owned(), "1".to_owned())])
    );
}

#[test]
fn a_checkpoint_copies_every_level_and_the_memtable_with_its_tombstones() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, source(), inline());
    commit(&storage, &[put("a", "1"), put("b", "2")]);
    storage
        .compact_range(KeyRange::all())
        .expect("the compaction succeeds");
    commit(&storage, &[put("c", "3")]);
    storage.flush().expect("the flush succeeds");
    // In the memtable: a tombstone that hides a version in a deeper level.
    commit(&storage, &[delete("a"), put("d", "4")]);
    storage.checkpoint(copy()).expect("the checkpoint succeeds");

    let tables = |dir| {
        names(&*vfs, dir)
            .into_iter()
            .filter(|name| name.ends_with(".sst"))
            .count()
    };
    // The compaction's file, the flush's, and one for the memtable; no WAL.
    assert_eq!(tables(copy()), 3);
    assert!(
        !names(&*vfs, copy())
            .iter()
            .any(|name| name.ends_with(".wal")),
        "{:?}",
        names(&*vfs, copy())
    );
    assert_eq!(
        read_identity(&*vfs, copy()).expect("the copy's `IDENTITY` reads"),
        read_identity(&*vfs, source()).expect("the source's `IDENTITY` reads")
    );
    let restored = open(&vfs, copy(), inline());
    let expected: BTreeMap<String, String> = [("b", "2"), ("c", "3"), ("d", "4")]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    assert_eq!(everything(&restored), expected);
    assert_eq!(
        restored
            .get(b"a", &restored.snapshot())
            .expect("the read succeeds"),
        None
    );
    assert_eq!(restored.snapshot().sequence().get(), 5);
    // The source goes on as before.
    commit(&storage, &[put("e", "5")]);
    assert_eq!(everything(&storage).len(), 4);
}

#[test]
fn a_checkpoint_of_a_new_database_opens_empty() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, source(), inline());
    storage.checkpoint(copy()).expect("the checkpoint succeeds");
    let restored = open(&vfs, copy(), inline());
    assert_eq!(restored.snapshot().sequence(), Sequence::ZERO);
    assert!(everything(&restored).is_empty());
    let report = restored.check();
    assert!(report.is_sound(), "{report}");
}

#[test]
fn a_checkpoint_refuses_a_destination_that_is_not_empty() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, source(), inline());
    commit(&storage, &[put("a", "1")]);
    vfs.create_dir_all(copy()).expect("the directory is made");
    vfs.create_new(&copy().join("notes.txt"))
        .expect("the file is created")
        .append(b"keep me")
        .expect("the file is written");
    match storage.checkpoint(copy()) {
        Err(StorageError::InvalidInput(InvalidInput::DestinationNotEmpty)) => {}
        other => panic!("expected `DestinationNotEmpty`, got {other:?}"),
    }
    assert_eq!(names(&*vfs, copy()), ["notes.txt"]);
    // The database's own directory isn't empty either.
    match storage.checkpoint(source()) {
        Err(StorageError::InvalidInput(InvalidInput::DestinationNotEmpty)) => {}
        other => panic!("expected `DestinationNotEmpty`, got {other:?}"),
    }
}

#[test]
fn a_failed_checkpoint_leaves_no_current_and_writes_go_on() {
    let vfs = Arc::new(FaultVfs::new(MemVfs::new(), DirProfile::Unix));
    let storage = open(&vfs, source(), inline());
    commit(&storage, &[put("a", "1")]);
    storage.flush().expect("the flush succeeds");
    // The first file the checkpoint creates is the SST file's copy.
    vfs.fail_at(OpKind::CreateNew, 1, io::ErrorKind::Other);
    match storage.checkpoint(copy()) {
        Err(StorageError::Io(error)) if error.op() == OpKind::CreateNew => {}
        other => panic!("expected the copy's creation to fail, got {other:?}"),
    }
    assert!(
        !names(&*vfs, copy()).contains(&CURRENT_FILE.to_owned()),
        "{:?}",
        names(&*vfs, copy())
    );
    commit(&storage, &[put("b", "2")]);
    let elsewhere = Path::new("backups/second");
    storage
        .checkpoint(elsewhere)
        .expect("a second checkpoint succeeds");
    let restored = open(&vfs, elsewhere, inline());
    assert_eq!(everything(&restored).len(), 2);
}
