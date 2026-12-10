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

//! Reads through the public API: `Storage::get` and `Storage::iter` at
//! snapshots and the writer view, over the active memtable, a memtable
//! waiting for its flush, and SST files; what a flush, a halt, and a
//! damaged file do to them.

use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use softshell_core::limits::Limits;
use softshell_platform::fault::{DirProfile, FaultVfs};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{OpKind, Vfs};
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::db::{Snapshot, Storage, StorageOptions};
use softshell_storage::error::{CorruptionDetail, StorageError};
use softshell_storage::iter::{Direction, KeyRange};
use softshell_storage::sst::{Part, SstError};

/// How long a test waits for another thread before it fails.
const WAIT: Duration = Duration::from_secs(10);

fn dir() -> &'static Path {
    Path::new("db")
}

/// A `Storage` over a `FaultVfs` over a `MemVfs`, and the `FaultVfs`.
fn open() -> (Arc<FaultVfs>, Arc<Storage>) {
    let vfs = Arc::new(FaultVfs::new(MemVfs::new(), DirProfile::Unix));
    let storage =
        Storage::open(vfs.clone(), dir(), StorageOptions::default()).expect("a new database opens");
    (vfs, Arc::new(storage))
}

/// One put of a key and a value, or a delete of a key with `None`.
type Op<'a> = (&'a str, Option<&'a str>);

/// Commits `ops` as one batch under `SyncPolicy::Always`.
fn commit(storage: &Storage, ops: &[Op<'_>]) {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for (key, value) in ops {
        match value {
            Some(value) => batch.put(key.as_bytes(), value.as_bytes()),
            None => batch.delete(key.as_bytes()),
        }
        .expect("short keys and values fit the default limits");
    }
    storage
        .write(batch, SyncPolicy::Always)
        .expect("the commit succeeds");
}

fn get(storage: &Storage, key: &str, at: &Snapshot) -> Option<String> {
    storage
        .get(key.as_bytes(), at)
        .expect("the read succeeds")
        .map(|value| String::from_utf8(value).expect("the tests write UTF-8 values"))
}

/// Every key and value in `range` at `at`, walked in `direction`.
fn scan(
    storage: &Storage,
    range: KeyRange,
    at: &Snapshot,
    direction: Direction,
) -> Vec<(String, String)> {
    storage
        .iter(range, at, direction)
        .expect("the iterator starts")
        .map(|item| {
            let (key, value) = item.expect("each item reads");
            (
                String::from_utf8(key).expect("the tests write UTF-8 keys"),
                String::from_utf8(value).expect("the tests write UTF-8 values"),
            )
        })
        .collect()
}

fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

/// The SST files in the database directory.
fn tables(vfs: &dyn Vfs) -> Vec<PathBuf> {
    let mut names = vfs.list_dir(dir()).expect("the directory lists");
    names.sort();
    names
        .into_iter()
        .filter(|name| name.to_string_lossy().ends_with(".sst"))
        .map(|name| dir().join(name))
        .collect()
}

#[test]
fn get_reads_each_snapshot_as_it_was() {
    let (_vfs, storage) = open();
    let empty = storage.snapshot();
    commit(&storage, &[("tide", Some("low")), ("moon", Some("new"))]);
    let first = storage.snapshot();
    storage.flush().expect("the flush succeeds");
    commit(&storage, &[("tide", Some("high")), ("moon", None)]);
    let second = storage.snapshot();

    assert_eq!(get(&storage, "tide", &empty), None);
    assert_eq!(get(&storage, "tide", &first), Some("low".into()));
    assert_eq!(get(&storage, "moon", &first), Some("new".into()));
    // The memtable's tombstone hides the value in the SST file.
    assert_eq!(get(&storage, "tide", &second), Some("high".into()));
    assert_eq!(get(&storage, "moon", &second), None);
    assert_eq!(get(&storage, "wave", &second), None);
    assert_eq!(get(&storage, "", &second), None);

    storage.flush().expect("the flush succeeds");
    let third = storage.snapshot();
    assert_eq!(get(&storage, "tide", &third), Some("high".into()));
    // A newer file's tombstone hides the older file's value.
    assert_eq!(get(&storage, "moon", &third), None);
    assert_eq!(get(&storage, "tide", &first), Some("low".into()));
}

#[test]
fn a_snapshot_reads_the_same_before_and_after_a_flush() {
    let (_vfs, storage) = open();
    commit(
        &storage,
        &[("a", Some("1")), ("b", Some("1")), ("c", Some("1"))],
    );
    storage.flush().expect("the flush succeeds");
    commit(&storage, &[("b", None), ("d", Some("2")), ("a", Some("2"))]);
    let at = storage.snapshot();

    let read = |at: &Snapshot| {
        let forward = scan(&storage, KeyRange::all(), at, Direction::Forward);
        let reverse = scan(&storage, KeyRange::all(), at, Direction::Reverse);
        let values: Vec<_> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|key| get(&storage, key, at))
            .collect();
        (forward, reverse, values)
    };
    let before = read(&at);
    assert_eq!(before.0, pairs(&[("a", "2"), ("c", "1"), ("d", "2")]));
    assert_eq!(before.1, pairs(&[("d", "2"), ("c", "1"), ("a", "2")]));
    assert_eq!(
        before.2,
        [
            Some("2".into()),
            None,
            Some("1".into()),
            Some("2".into()),
            None
        ]
    );

    storage.flush().expect("the flush succeeds");
    assert_eq!(read(&at), before);
    assert_eq!(read(&storage.snapshot()), before);
}

#[test]
fn iter_walks_ranges_and_prefixes_in_both_directions() {
    let (_vfs, storage) = open();
    commit(
        &storage,
        &[
            ("shell:1", Some("a")),
            ("shell:2", Some("b")),
            ("shell:3", Some("c")),
            ("shelf", Some("d")),
            ("shell;", Some("e")),
        ],
    );
    storage.flush().expect("the flush succeeds");
    commit(&storage, &[("shell:2", None), ("shell:4", Some("f"))]);
    let at = storage.snapshot();

    let prefix = scan(
        &storage,
        KeyRange::prefix(b"shell:"),
        &at,
        Direction::Forward,
    );
    assert_eq!(
        prefix,
        pairs(&[("shell:1", "a"), ("shell:3", "c"), ("shell:4", "f")])
    );
    let prefix = scan(
        &storage,
        KeyRange::prefix(b"shell:"),
        &at,
        Direction::Reverse,
    );
    assert_eq!(
        prefix,
        pairs(&[("shell:4", "f"), ("shell:3", "c"), ("shell:1", "a")])
    );

    let range = || {
        KeyRange::new(
            Bound::Excluded(&b"shell:1"[..]),
            Bound::Included(&b"shell:4"[..]),
        )
    };
    let forward = scan(&storage, range(), &at, Direction::Forward);
    assert_eq!(forward, pairs(&[("shell:3", "c"), ("shell:4", "f")]));
    let reverse = scan(&storage, range(), &at, Direction::Reverse);
    assert_eq!(reverse, pairs(&[("shell:4", "f"), ("shell:3", "c")]));

    let nothing = KeyRange::new(Bound::Included(&b"z"[..]), Bound::Excluded(&b"a"[..]));
    assert_eq!(scan(&storage, nothing, &at, Direction::Forward), []);
    let after_all = KeyRange::prefix(b"zz");
    assert_eq!(scan(&storage, after_all, &at, Direction::Reverse), []);
}

#[test]
fn a_prefix_of_ff_bytes_reads_to_the_last_key() {
    let (_vfs, storage) = open();
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for key in [
        &b"\xFE"[..],
        b"\xFE\xFF",
        b"\xFF",
        b"\xFF\x00",
        b"\xFF\xFF\xFF",
    ] {
        batch
            .put(key, b"")
            .expect("short keys fit the default limits");
    }
    storage
        .write(batch, SyncPolicy::Always)
        .expect("the commit succeeds");
    let at = storage.snapshot();
    let keys = |range: KeyRange, direction| -> Vec<Vec<u8>> {
        storage
            .iter(range, &at, direction)
            .expect("the iterator starts")
            .map(|item| item.expect("each item reads").0)
            .collect()
    };
    assert_eq!(
        keys(KeyRange::prefix(b"\xFF"), Direction::Forward),
        [&b"\xFF"[..], b"\xFF\x00", b"\xFF\xFF\xFF"]
    );
    assert_eq!(
        keys(KeyRange::prefix(b"\xFE\xFF"), Direction::Reverse),
        [&b"\xFE\xFF"[..]]
    );
}

#[test]
fn the_writer_view_reads_a_commit_before_it_is_visible() {
    let (_vfs, storage) = open();
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    batch
        .put(b"tide", b"high")
        .expect("a short key and value fit the default limits");
    // Not synced until a ticket waits on it.
    let ticket = storage
        .append(batch, SyncPolicy::Always)
        .expect("the append succeeds");

    assert_eq!(get(&storage, "tide", &storage.snapshot()), None);
    let view = storage.writer_view();
    assert_eq!(get(&storage, "tide", &view), Some("high".into()));
    assert_eq!(
        scan(&storage, KeyRange::all(), &view, Direction::Forward),
        pairs(&[("tide", "high")])
    );

    ticket.wait().expect("the sync succeeds");
    assert_eq!(
        get(&storage, "tide", &storage.snapshot()),
        Some("high".into())
    );
}

#[test]
fn reads_find_a_memtable_waiting_for_its_flush() {
    let (vfs, storage) = open();
    commit(&storage, &[("tide", Some("high")), ("moon", Some("new"))]);
    // The commits are synced, so the flush's first sync is its SST file's.
    let hold = vfs.hold_sync(1);
    let flusher = {
        let storage = Arc::clone(&storage);
        thread::spawn(move || storage.flush())
    };
    assert!(hold.wait_reached(WAIT), "the flush never synced its file");

    let waiting = storage.snapshot();
    assert_eq!(
        format!("{waiting:?}"),
        "Snapshot { sequence: Sequence(2), memtables: 2, files: 0 }"
    );
    assert_eq!(get(&storage, "tide", &waiting), Some("high".into()));
    assert_eq!(
        scan(&storage, KeyRange::all(), &waiting, Direction::Reverse),
        pairs(&[("tide", "high"), ("moon", "new")])
    );

    hold.release();
    flusher
        .join()
        .expect("the flushing thread doesn't panic")
        .expect("the flush succeeds");
    let flushed = storage.snapshot();
    assert_eq!(
        format!("{flushed:?}"),
        "Snapshot { sequence: Sequence(2), memtables: 1, files: 1 }"
    );
    for at in [&waiting, &flushed] {
        assert_eq!(get(&storage, "moon", at), Some("new".into()));
        assert_eq!(
            scan(&storage, KeyRange::all(), at, Direction::Forward),
            pairs(&[("moon", "new"), ("tide", "high")])
        );
    }
}

#[test]
fn reads_go_on_after_writes_halt() {
    let (vfs, storage) = open();
    commit(&storage, &[("tide", Some("high"))]);
    storage.flush().expect("the flush succeeds");
    commit(&storage, &[("moon", Some("new"))]);
    vfs.fail_at(OpKind::SyncData, 1, io::ErrorKind::Other);
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    batch
        .put(b"wave", b"tall")
        .expect("a short key and value fit the default limits");
    assert!(matches!(
        storage.write(batch, SyncPolicy::Always),
        Err(StorageError::Io(_))
    ));

    let at = storage.snapshot();
    assert_eq!(get(&storage, "tide", &at), Some("high".into()));
    assert_eq!(get(&storage, "wave", &at), None);
    assert_eq!(
        scan(&storage, KeyRange::all(), &at, Direction::Forward),
        pairs(&[("moon", "new"), ("tide", "high")])
    );
}

#[test]
fn a_damaged_file_is_reported_not_served() {
    let (vfs, storage) = open();
    commit(&storage, &[("a", Some("1")), ("b", Some("2"))]);
    storage.flush().expect("the flush succeeds");
    let [path] = tables(&*vfs).try_into().expect("one SST file");

    // Change the first byte of the first data block.
    let len = usize::try_from(vfs.file_size(&path).expect("the file has a size"))
        .expect("a test file's size fits a usize");
    let mut bytes = vec![0; len];
    vfs.open_read(&path)
        .expect("the file opens")
        .read_exact_at(0, &mut bytes)
        .expect("the file reads");
    bytes[0] ^= 0x01;
    vfs.remove(&path).expect("the file is removed");
    let mut file = vfs.create_new(&path).expect("the file is created again");
    file.append(&bytes).expect("the file is written");
    drop(file);

    let at = storage.snapshot();
    let assert_damaged = |result: Result<_, StorageError>| match result {
        Err(StorageError::Corruption {
            file,
            offset: 0,
            detail:
                CorruptionDetail::Sst(SstError::BlockChecksum {
                    part: Part::Data,
                    handle,
                }),
        }) => {
            assert_eq!(file, path);
            assert_eq!(handle.offset, 0);
        }
        other => panic!("expected a damaged data block, got {other:?}"),
    };
    assert_damaged(storage.get(b"a", &at).map(|_| ()));
    for direction in [Direction::Forward, Direction::Reverse] {
        assert_damaged(storage.iter(KeyRange::all(), &at, direction).map(|_| ()));
    }
}

#[test]
fn a_read_that_fails_mid_walk_ends_the_iterator() {
    let (vfs, storage) = open();
    // About 30 KiB of values: several 4 KiB data blocks in one file.
    let values: Vec<(String, String)> = (0..300)
        .map(|n| (format!("key{n:03}"), format!("{n:0>100}")))
        .collect();
    let ops: Vec<Op<'_>> = values
        .iter()
        .map(|(key, value)| (key.as_str(), Some(value.as_str())))
        .collect();
    commit(&storage, &ops);
    storage.flush().expect("the flush succeeds");

    let at = storage.snapshot();
    let mut iter = storage
        .iter(KeyRange::all(), &at, Direction::Forward)
        .expect("the iterator starts");
    // The file and its first data block are read: the next block's read
    // fails.
    vfs.fail_at(OpKind::ReadExactAt, 1, io::ErrorKind::Other);
    let mut read = 0;
    let error = loop {
        match iter.next() {
            Some(Ok((key, _))) => {
                assert_eq!(key, values[read].0.as_bytes());
                read += 1;
            }
            Some(Err(error)) => break error,
            None => panic!("every block read, but one read was set to fail"),
        }
    };
    assert!(read > 0 && read < values.len(), "{read} keys read");
    match error {
        StorageError::Io(error) => assert_eq!(error.op(), OpKind::ReadExactAt),
        other => panic!("expected the failed read, got {other:?}"),
    }
    assert!(iter.next().is_none());
    assert!(iter.next().is_none());
}

#[test]
fn reads_are_debug_printed_without_key_bytes() {
    let (_vfs, storage) = open();
    commit(&storage, &[("secret", Some("value"))]);
    let at = storage.snapshot();
    let iter = storage
        .iter(KeyRange::prefix(b"secret"), &at, Direction::Forward)
        .expect("the iterator starts");
    assert_eq!(
        format!("{iter:?}"),
        "StorageIter { sources: 1, direction: Forward, at: Sequence(1), done: false, .. }"
    );
    assert_eq!(
        format!("{at:?}"),
        "Snapshot { sequence: Sequence(1), memtables: 1, files: 0 }"
    );
}
