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

//! Opening a database: recovery after a clean close and after a crash, the
//! flush of full memtables, halting after a failed flush, and what open
//! deletes, keeps, and refuses. A `FaultVfs` fails operations and crashes.
//! The tests read the recovered commits from the SST files, because after
//! an open every commit is in one, and that checks the files themselves
//! rather than reads through `Storage`.

use std::ffi::OsString;
use std::io;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use softshell_codec::framing::{FilePosition, Reader};
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_core::log::{self, Level};
use softshell_platform::error::VfsError;
use softshell_platform::fault::{DirProfile, FaultVfs, Tear};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{FileLock, OpKind, RandomAccessFile, Vfs, WritableFile};
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::db::{Storage, StorageOptions};
use softshell_storage::error::{CorruptionDetail, StorageError};
use softshell_storage::manifest::{CurrentError, read_identity, read_manifest};
use softshell_storage::sst::Table;
use softshell_storage::wal::SegmentHeader;

/// The database's directory.
const DIR: &str = "db";

/// One operation: its sequence number, its key, and its value, or `None`
/// for a delete.
type Op = (u64, Vec<u8>, Option<Vec<u8>>);

fn dir() -> &'static Path {
    Path::new(DIR)
}

fn open(vfs: &Arc<impl Vfs>) -> Result<Storage, StorageError> {
    open_with(vfs, StorageOptions::default())
}

fn open_with(vfs: &Arc<impl Vfs>, options: StorageOptions) -> Result<Storage, StorageError> {
    let vfs: Arc<dyn Vfs> = vfs.clone();
    Storage::open(vfs, dir(), options)
}

fn fault_vfs(profile: DirProfile) -> Arc<FaultVfs> {
    Arc::new(FaultVfs::new(MemVfs::new(), profile))
}

/// Commits `ops`, puts and deletes, as one batch under `sync`, and records
/// them in `model` once the commit returns.
fn commit(
    storage: &Storage,
    model: &mut Vec<Op>,
    ops: &[(&str, Option<&str>)],
    sync: SyncPolicy,
) -> u64 {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for (key, value) in ops {
        match value {
            Some(value) => batch
                .put(key.as_bytes(), value.as_bytes())
                .expect("short keys and values fit the default limits"),
            None => batch
                .delete(key.as_bytes())
                .expect("short keys fit the default limits"),
        }
    }
    let last = storage
        .write(batch, sync)
        .expect("the commit succeeds")
        .get();
    let count = u64::try_from(ops.len()).expect("a test commits a few operations");
    let first = last + 1 - count;
    for (sequence, (key, value)) in (first..).zip(ops) {
        model.push((
            sequence,
            key.as_bytes().to_vec(),
            value.map(|value| value.as_bytes().to_vec()),
        ));
    }
    last
}

/// Every version in every SST file in the directory, by sequence number.
fn contents(vfs: &dyn Vfs) -> Vec<Op> {
    let mut ops = Vec::new();
    for name in names(vfs) {
        if !name.ends_with(".sst") {
            continue;
        }
        let table =
            Table::open(vfs, &dir().join(&name), &Limits::default()).expect("each SST file opens");
        for entry in table.iter() {
            let entry = entry.expect("each SST block reads");
            ops.push((
                entry.sequence().get(),
                entry.user_key().to_vec(),
                entry.value().map(<[u8]>::to_vec),
            ));
        }
    }
    ops.sort();
    ops
}

/// The names in the directory, sorted.
fn names(vfs: &dyn Vfs) -> Vec<String> {
    names_in(vfs, dir())
}

fn names_in(vfs: &dyn Vfs, dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = vfs
        .list_dir(dir)
        .expect("the directory lists")
        .into_iter()
        .map(|name| name.into_string().expect("the engine's names are UTF-8"))
        .collect();
    names.sort();
    names
}

fn read(vfs: &dyn Vfs, path: &Path) -> Vec<u8> {
    let file = vfs.open_read(path).expect("the file exists");
    let mut bytes = vec![0; usize::try_from(file.len()).expect("a test file fits in memory")];
    file.read_exact_at(0, &mut bytes).expect("the file reads");
    bytes
}

/// Puts a file at `path` holding `bytes`, replacing any there, and its
/// directory if it is missing.
fn put_file(vfs: &dyn Vfs, path: &Path, bytes: &[u8]) {
    if vfs.file_size(path).is_ok() {
        vfs.remove(path).expect("the old file is removed");
    }
    if let Some(parent) = path.parent() {
        vfs.create_dir_all(parent).expect("the directory is made");
    }
    vfs.create_new(path)
        .expect("the file is created")
        .append(bytes)
        .expect("the file is written");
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
        Err(StorageError::Io(error)) => assert_eq!(error.op(), op, "{error}"),
        other => panic!("expected an I/O error from {op:?}, got {other:?}"),
    }
}

#[track_caller]
fn corruption<T: std::fmt::Debug>(
    result: Result<T, StorageError>,
) -> (std::path::PathBuf, u64, CorruptionDetail) {
    match result {
        Err(StorageError::Corruption {
            file,
            offset,
            detail,
        }) => (file, offset, detail),
        other => panic!("expected corruption, got {other:?}"),
    }
}

/// The messages logged at `level`.
fn logged(logs: &[log::Entry], level: Level) -> Vec<&str> {
    logs.iter()
        .filter(|entry| entry.level == level)
        .map(|entry| entry.message.as_str())
        .collect()
}

/// The message open logs when it deletes `path` for the reason `why`. The
/// engine joins paths, which puts the OS's separator in them, `\` on
/// Windows, so the caller passes a path joined the same way.
fn deleted(path: &Path, why: &str) -> String {
    format!("deleted {}: {why}", path.display())
}

#[test]
fn a_database_reopens_with_every_commit_after_a_clean_close() {
    let vfs = Arc::new(MemVfs::new());
    let mut model = Vec::new();
    let storage = open(&vfs).unwrap();
    commit(
        &storage,
        &mut model,
        &[("a", Some("1"))],
        SyncPolicy::Always,
    );
    commit(
        &storage,
        &mut model,
        &[("b", Some("2")), ("a", None)],
        SyncPolicy::Never,
    );
    let hour = SyncPolicy::Interval(Duration::from_secs(3600));
    assert_eq!(commit(&storage, &mut model, &[("c", Some("3"))], hour), 4);
    storage.close().unwrap();
    assert_eq!(
        names(&*vfs),
        [
            "000001.wal",
            "CURRENT",
            "IDENTITY",
            "LOCK",
            "MANIFEST-000002",
            "tmp"
        ]
    );

    let (storage, logs) = log::capture(|| open(&vfs).unwrap());
    // Every commit is back, in an SST file, and visible.
    assert_eq!(contents(&*vfs), model);
    assert_eq!(storage.snapshot().sequence().get(), 4);
    assert_eq!(storage.writer_view().sequence().get(), 4);
    assert_eq!(
        names(&*vfs),
        [
            "000003.sst",
            "000004.wal",
            "CURRENT",
            "IDENTITY",
            "LOCK",
            "MANIFEST-000005",
            "tmp"
        ]
    );
    assert_eq!(
        logged(&logs, Level::Info),
        [
            deleted(&dir().join("000001.wal"), "its commits are in SST files"),
            deleted(&dir().join("MANIFEST-000002"), "`CURRENT` doesn't name it"),
        ]
    );
    assert!(logged(&logs, Level::Warn).is_empty(), "{logs:?}");

    // Sequence numbers go on from the last one recovered.
    assert_eq!(
        commit(
            &storage,
            &mut model,
            &[("d", Some("4"))],
            SyncPolicy::Always
        ),
        5
    );
    drop(storage);
    let storage = open(&vfs).unwrap();
    assert_eq!(contents(&*vfs), model);
    assert_eq!(storage.snapshot().sequence().get(), 5);
    storage.close().unwrap();
}

#[test]
fn an_empty_database_reopens_empty() {
    let vfs = Arc::new(MemVfs::new());
    open(&vfs).unwrap().close().unwrap();
    let storage = open(&vfs).unwrap();
    assert_eq!(storage.snapshot().sequence().get(), 0);
    assert_eq!(
        names(&*vfs),
        [
            "000003.wal",
            "CURRENT",
            "IDENTITY",
            "LOCK",
            "MANIFEST-000004",
            "tmp"
        ]
    );
    storage.close().unwrap();
}

#[test]
fn a_database_reopens_with_every_synced_commit_after_a_crash() {
    for profile in [DirProfile::Unix, DirProfile::Ntfs] {
        let vfs = fault_vfs(profile);
        let mut model = Vec::new();
        let storage = open(&vfs).unwrap();
        commit(
            &storage,
            &mut model,
            &[("a", Some("1"))],
            SyncPolicy::Always,
        );
        // Durable only after a sync, which never comes.
        commit(
            &storage,
            &mut Vec::new(),
            &[("b", Some("2"))],
            SyncPolicy::Never,
        );
        let hour = SyncPolicy::Interval(Duration::from_secs(3600));
        commit(&storage, &mut Vec::new(), &[("c", Some("3"))], hour);
        vfs.crash(Tear::DropAll).unwrap();
        // The crash made its handles stale: its final sync fails.
        let (_, logs) = log::capture(|| drop(storage));
        assert_eq!(logged(&logs, Level::Error).len(), 1, "{logs:?}");

        let storage = open(&vfs).unwrap();
        assert_eq!(contents(&*vfs), model, "{profile:?}");
        assert_eq!(storage.snapshot().sequence().get(), 1);
        // The next commit takes the number the lost one had.
        assert_eq!(
            commit(
                &storage,
                &mut model,
                &[("d", Some("4"))],
                SyncPolicy::Always
            ),
            2
        );
        vfs.crash(Tear::DropAll).unwrap();
        let (_, _) = log::capture(|| drop(storage));
        let storage = open(&vfs).unwrap();
        assert_eq!(contents(&*vfs), model, "{profile:?}");
        storage.close().unwrap();
    }
}

#[test]
fn a_torn_tail_is_dropped_logged_and_never_read_again() {
    let vfs = fault_vfs(DirProfile::Unix);
    let mut model = Vec::new();
    let storage = open(&vfs).unwrap();
    commit(
        &storage,
        &mut model,
        &[("a", Some("1"))],
        SyncPolicy::Always,
    );
    let synced = vfs.file_size(&dir().join("000001.wal")).unwrap();
    let long = "v".repeat(2000);
    commit(
        &storage,
        &mut Vec::new(),
        &[("b", Some(&long))],
        SyncPolicy::Never,
    );
    vfs.crash(Tear::KeepAlignedPrefix {
        align: Tear::SECTOR,
    })
    .unwrap();
    let (_, _) = log::capture(|| drop(storage));
    let kept = vfs.file_size(&dir().join("000001.wal")).unwrap();
    assert!(synced < kept, "the crash kept part of the second record");

    let (storage, logs) = log::capture(|| open(&vfs).unwrap());
    assert_eq!(
        logged(&logs, Level::Warn),
        [format!(
            "WAL segment {} ends in a torn tail at offset {synced}: replay dropped its last {} bytes",
            dir().join("000001.wal").display(),
            kept - synced
        )]
    );
    assert_eq!(contents(&*vfs), model);
    // The torn segment is gone, so a later open never reads it as an
    // earlier segment, where its damage would be corruption.
    assert!(!names(&*vfs).contains(&"000001.wal".to_owned()));
    commit(
        &storage,
        &mut model,
        &[("c", Some("3"))],
        SyncPolicy::Always,
    );
    storage.close().unwrap();
    let storage = open(&vfs).unwrap();
    assert_eq!(contents(&*vfs), model);
    storage.close().unwrap();
}

#[test]
fn halt_on_flush_error() {
    // The flush's SST sync, its manifest sync, and its SST rename.
    for (op, nth) in [
        (OpKind::SyncData, 1),
        (OpKind::SyncData, 2),
        (OpKind::RenameDurable, 1),
    ] {
        let vfs = fault_vfs(DirProfile::Unix);
        let mut model = Vec::new();
        let storage = open(&vfs).unwrap();
        commit(
            &storage,
            &mut model,
            &[("a", Some("1"))],
            SyncPolicy::Always,
        );
        commit(
            &storage,
            &mut model,
            &[("b", Some("2"))],
            SyncPolicy::Always,
        );
        vfs.fail_at(op, nth, io::ErrorKind::Other);
        assert_io(storage.flush(), op);

        // Every later write is refused, and flushes too.
        assert_halted(storage.write(
            {
                let mut batch = WriteBatch::new(1 << 20, &Limits::default());
                batch.put(b"c", b"3").unwrap();
                batch
            },
            SyncPolicy::Always,
        ));
        assert_halted(storage.flush());
        // Snapshots go on.
        assert_eq!(storage.snapshot().sequence().get(), 2);
        assert_halted(storage.close());

        // Reopening recovers every commit, and empties `tmp/`.
        let storage = open(&vfs).unwrap();
        assert_eq!(contents(&*vfs), model, "{op:?} {nth}");
        assert_eq!(storage.snapshot().sequence().get(), 2);
        assert!(names_in(&*vfs, &dir().join("tmp")).is_empty());
        commit(
            &storage,
            &mut model,
            &[("c", Some("3"))],
            SyncPolicy::Always,
        );
        storage.close().unwrap();
    }
}

#[test]
fn full_memtables_switch_and_flush() {
    let vfs = Arc::new(MemVfs::new());
    let mut options = StorageOptions::default();
    options.memtable_bytes = 200;
    // No compaction, which would merge the level-0 files this test counts
    // and leave replaced files on disk for a moment while `contents` reads
    // every file.
    options.l0_compaction_trigger = NonZeroUsize::MAX;
    let mut model = Vec::new();
    let storage = open_with(&vfs, options.clone()).unwrap();
    let policies = [
        SyncPolicy::Always,
        SyncPolicy::Never,
        SyncPolicy::Interval(Duration::from_millis(5)),
    ];
    for n in 0..60_u64 {
        let key = format!("key{n:03}");
        let value = format!("value{n:03}");
        let sync = policies[usize::try_from(n % 3).unwrap()];
        assert_eq!(
            commit(&storage, &mut model, &[(&key, Some(&value))], sync),
            n + 1
        );
    }
    storage.flush().unwrap();
    // Every commit is in an SST file, and only the active segment is left.
    assert_eq!(contents(&*vfs), model);
    let segments: Vec<_> = names(&*vfs)
        .into_iter()
        .filter(|name| name.ends_with(".wal"))
        .collect();
    assert_eq!(segments.len(), 1, "{segments:?}");
    assert!(
        names(&*vfs)
            .iter()
            .filter(|name| name.ends_with(".sst"))
            .count()
            > 5
    );
    // A flush with nothing to flush returns at once.
    storage.flush().unwrap();
    storage.close().unwrap();

    let storage = open_with(&vfs, options).unwrap();
    assert_eq!(contents(&*vfs), model);
    assert_eq!(storage.snapshot().sequence().get(), 60);
    storage.close().unwrap();
}

/// A `MemVfs` whose first removal of a WAL segment tells the test it was
/// reached, then waits until the test lets it go on.
struct HeldRemove {
    inner: MemVfs,
    /// Taken by the first removal of a WAL segment.
    hold: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}

impl Vfs for HeldRemove {
    fn create_new(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        self.inner.create_new(path)
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        self.inner.open_append(path)
    }

    fn open_read(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>, VfsError> {
        self.inner.open_read(path)
    }

    fn remove(&self, path: &Path) -> Result<(), VfsError> {
        if path.extension().is_some_and(|extension| extension == "wal") {
            let held = self
                .hold
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some((reached, release)) = held {
                // Either can fail only once the test has failed and dropped
                // its end; the removal then goes on, so closing the
                // database can't wait for it forever.
                let _ = reached.send(());
                let _ = release.recv_timeout(Duration::from_secs(10));
            }
        }
        self.inner.remove(path)
    }

    fn rename_durable(&self, from: &Path, to: &Path) -> Result<(), VfsError> {
        self.inner.rename_durable(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> Result<(), VfsError> {
        self.inner.sync_dir(dir)
    }

    fn create_dir_all(&self, dir: &Path) -> Result<(), VfsError> {
        self.inner.create_dir_all(dir)
    }

    fn list_dir(&self, dir: &Path) -> Result<Vec<OsString>, VfsError> {
        self.inner.list_dir(dir)
    }

    fn file_size(&self, path: &Path) -> Result<u64, VfsError> {
        self.inner.file_size(path)
    }

    fn lock_exclusive(&self, path: &Path) -> Result<FileLock, VfsError> {
        self.inner.lock_exclusive(path)
    }
}

#[test]
fn flush_returns_only_after_deleting_the_segments_it_made_obsolete() {
    let (reached_sender, reached) = mpsc::channel();
    let (release, release_receiver) = mpsc::channel();
    let vfs = Arc::new(HeldRemove {
        inner: MemVfs::new(),
        hold: Mutex::new(Some((reached_sender, release_receiver))),
    });
    let storage = Arc::new(open_with(&vfs, StorageOptions::default()).unwrap());
    commit(
        &storage,
        &mut Vec::new(),
        &[("a", Some("1"))],
        SyncPolicy::Always,
    );
    let flushing = {
        let storage = Arc::clone(&storage);
        thread::spawn(move || storage.flush())
    };
    reached
        .recv_timeout(Duration::from_secs(10))
        .expect("the flush deletes the segment it made obsolete");
    // A flush that returned before the deletion has time to finish here.
    thread::sleep(Duration::from_millis(50));
    assert!(
        !flushing.is_finished(),
        "the flush returned while its old segment was still on disk"
    );
    release.send(()).unwrap();
    flushing.join().unwrap().unwrap();
    let segments: Vec<String> = names(&*vfs)
        .into_iter()
        .filter(|name| name.ends_with(".wal"))
        .collect();
    assert_eq!(segments.len(), 1, "{segments:?}");
    Arc::into_inner(storage).unwrap().close().unwrap();
}

#[test]
fn a_switch_before_every_commit_keeps_every_commit() {
    let vfs = Arc::new(MemVfs::new());
    let mut options = StorageOptions::default();
    options.memtable_bytes = 0;
    // No compaction of the files the reopen flushes, which would leave
    // replaced files on disk for a moment while `contents` reads every file.
    options.l0_compaction_trigger = NonZeroUsize::MAX;
    let mut model = Vec::new();
    let storage = open_with(&vfs, options.clone()).unwrap();
    for n in 1..=8_u64 {
        let key = format!("k{n}");
        assert_eq!(
            commit(&storage, &mut model, &[(&key, None)], SyncPolicy::Never),
            n
        );
    }
    // Closing leaves the queued memtables to the next open.
    storage.close().unwrap();
    let storage = open_with(&vfs, options).unwrap();
    assert_eq!(contents(&*vfs), model);
    storage.close().unwrap();
}

#[test]
fn a_failed_switch_halts_writes() {
    let mut options = StorageOptions::default();
    options.memtable_bytes = 0;
    // Syncing the old segment fails, or creating the new one.
    for (sync, op) in [
        (SyncPolicy::Never, OpKind::SyncData),
        (SyncPolicy::Always, OpKind::CreateNew),
    ] {
        let vfs = fault_vfs(DirProfile::Unix);
        let mut model = Vec::new();
        let storage = open_with(&vfs, options.clone()).unwrap();
        commit(&storage, &mut model, &[("a", Some("1"))], sync);
        vfs.fail_at(op, 1, io::ErrorKind::Other);
        let mut batch = WriteBatch::new(1 << 20, &Limits::default());
        batch.put(b"b", b"2").unwrap();
        assert_io(storage.append(batch, SyncPolicy::Always), op);
        let mut batch = WriteBatch::new(1 << 20, &Limits::default());
        batch.put(b"c", b"3").unwrap();
        assert_halted(storage.append(batch, SyncPolicy::Never));
        assert_eq!(storage.writer_view().sequence().get(), 1);
        assert_halted(storage.close());

        let storage = open_with(&vfs, options.clone()).unwrap();
        assert_eq!(contents(&*vfs), model, "{op:?}");
        storage.close().unwrap();
    }
}

#[test]
fn open_deletes_the_files_no_version_needs_and_keeps_the_rest() {
    let vfs = Arc::new(MemVfs::new());
    let mut model = Vec::new();
    let storage = open(&vfs).unwrap();
    commit(
        &storage,
        &mut model,
        &[("a", Some("1"))],
        SyncPolicy::Always,
    );
    storage.close().unwrap();
    // A flush cut short, an SST no manifest lists, an old manifest, and
    // files that aren't the engine's.
    put_file(&*vfs, &dir().join("tmp/000090.sst"), b"partial");
    put_file(&*vfs, &dir().join("000091.sst"), b"orphan");
    put_file(&*vfs, &dir().join("MANIFEST-000092"), b"old");
    put_file(&*vfs, &dir().join("MANIFEST-5"), b"not ours");
    put_file(&*vfs, &dir().join("notes.txt"), b"not ours");

    let (storage, logs) = log::capture(|| open(&vfs).unwrap());
    assert_eq!(
        logged(&logs, Level::Info),
        [
            deleted(
                &dir().join("tmp").join("000090.sst"),
                "a write never finished it"
            ),
            deleted(&dir().join("000001.wal"), "its commits are in SST files"),
            deleted(&dir().join("MANIFEST-000002"), "`CURRENT` doesn't name it"),
            deleted(&dir().join("MANIFEST-000092"), "`CURRENT` doesn't name it"),
            deleted(&dir().join("000091.sst"), "the manifest doesn't list it"),
        ]
    );
    // New files take numbers past every one found.
    assert_eq!(
        names(&*vfs),
        [
            "000093.sst",
            "000094.wal",
            "CURRENT",
            "IDENTITY",
            "LOCK",
            "MANIFEST-000095",
            "MANIFEST-5",
            "notes.txt",
            "tmp"
        ]
    );
    assert_eq!(contents(&*vfs), model);
    storage.close().unwrap();
}

#[test]
fn the_database_id_persists_across_opens() {
    let vfs = Arc::new(MemVfs::new());
    open(&vfs).unwrap().close().unwrap();
    let id = read_identity(&*vfs, dir()).unwrap();
    let storage = open(&vfs).unwrap();
    assert_eq!(read_identity(&*vfs, dir()).unwrap(), id);
    // The new segment's and the new manifest's headers name it.
    let segment = read(&*vfs, &dir().join("000003.wal"));
    let header = Reader::new(&segment, FilePosition::Last)
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(SegmentHeader::decode(&header).unwrap().database, id);
    read_manifest(
        &*vfs,
        &dir().join("MANIFEST-000004"),
        id,
        &Limits::default(),
    )
    .unwrap();
    storage.close().unwrap();
    // Another database gets another ID.
    let other = Arc::new(MemVfs::new());
    open(&other).unwrap().close().unwrap();
    assert_ne!(read_identity(&*other, dir()).unwrap(), id);
}

#[test]
fn a_segment_from_another_database_fails_the_open() {
    let vfs = Arc::new(MemVfs::new());
    let mut model = Vec::new();
    let storage = open(&vfs).unwrap();
    commit(
        &storage,
        &mut model,
        &[("a", Some("1"))],
        SyncPolicy::Always,
    );
    storage.close().unwrap();
    let other = Arc::new(MemVfs::new());
    let theirs = open(&other).unwrap();
    commit(
        &theirs,
        &mut Vec::new(),
        &[("x", Some("9"))],
        SyncPolicy::Always,
    );
    theirs.close().unwrap();

    let foreign = dir().join("000003.wal");
    put_file(&*vfs, &foreign, &read(&*other, &dir().join("000001.wal")));
    assert_eq!(
        corruption(open(&vfs)),
        (
            foreign.clone(),
            0,
            CorruptionDetail::ForeignDatabase {
                expected: read_identity(&*vfs, dir()).unwrap(),
                found: read_identity(&*other, dir()).unwrap(),
            }
        )
    );
    // The failed open released the lock and changed nothing it needs.
    vfs.remove(&foreign).unwrap();
    let storage = open(&vfs).unwrap();
    assert_eq!(contents(&*vfs), model);
    storage.close().unwrap();
}

#[test]
fn missing_or_damaged_files_fail_the_open() {
    // `CURRENT` missing beside a WAL segment.
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs).unwrap();
    commit(
        &storage,
        &mut Vec::new(),
        &[("a", Some("1"))],
        SyncPolicy::Always,
    );
    storage.close().unwrap();
    let current = read(&*vfs, &dir().join("CURRENT"));
    vfs.remove(&dir().join("CURRENT")).unwrap();
    assert_eq!(
        corruption(open(&vfs)),
        (dir().join("CURRENT"), 0, CorruptionDetail::MissingFile)
    );

    // `CURRENT` damaged.
    let mut damaged = current.clone();
    damaged[30] ^= 1;
    put_file(&*vfs, &dir().join("CURRENT"), &damaged);
    assert!(matches!(
        corruption(open(&vfs)),
        (
            _,
            0,
            CorruptionDetail::Current(CurrentError::ChecksumMismatch { .. })
        )
    ));
    put_file(&*vfs, &dir().join("CURRENT"), &current);

    // `IDENTITY` missing beside `CURRENT`.
    let identity = read(&*vfs, &dir().join("IDENTITY"));
    vfs.remove(&dir().join("IDENTITY")).unwrap();
    assert_eq!(
        corruption(open(&vfs)),
        (dir().join("IDENTITY"), 0, CorruptionDetail::MissingFile)
    );
    put_file(&*vfs, &dir().join("IDENTITY"), &identity);

    // An SST file the manifest lists, missing.
    open(&vfs).unwrap().close().unwrap();
    vfs.remove(&dir().join("000003.sst")).unwrap();
    assert_eq!(
        corruption(open(&vfs)),
        (dir().join("000003.sst"), 0, CorruptionDetail::MissingFile)
    );
}

/// A flush syncs its manifest edit before it removes the WAL segments the
/// edit makes obsolete, so a crash can't tear an edit whose segments are
/// gone. When replay drops such an edit as torn, the manifest was damaged
/// after it was synced: open must fail, not delete the SST file that holds
/// the flushed commits.
#[test]
fn a_dropped_flush_edit_whose_segment_is_gone_fails_the_open() {
    let vfs = Arc::new(MemVfs::new());
    let mut model = Vec::new();
    let storage = open(&vfs).unwrap();
    commit(
        &storage,
        &mut model,
        &[("a", Some("1"))],
        SyncPolicy::Always,
    );
    storage.flush().unwrap();
    storage.close().unwrap();
    let files = names(&*vfs);
    assert_eq!(
        files,
        [
            "000003.wal",
            "000004.sst",
            "CURRENT",
            "IDENTITY",
            "LOCK",
            "MANIFEST-000002",
            "tmp"
        ]
    );
    let manifest = dir().join("MANIFEST-000002");
    let whole = read(&*vfs, &manifest);
    let mut damaged = whole.clone();
    *damaged.last_mut().unwrap() ^= 1;
    put_file(&*vfs, &manifest, &damaged);

    let (opened, logs) = log::capture(|| open(&vfs));
    assert_eq!(
        corruption(opened),
        (dir().join("000001.wal"), 0, CorruptionDetail::MissingFile)
    );
    assert_eq!(
        logged(&logs, Level::Warn),
        [format!(
            "manifest {} ends in a torn edit at offset 58: replay dropped its last 40 bytes",
            manifest.display()
        )]
    );
    assert_eq!(logged(&logs, Level::Info), Vec::<&str>::new());
    assert_eq!(names(&*vfs), files);
    assert_eq!(contents(&*vfs), model);

    // With the manifest whole again, the database opens with its commit.
    put_file(&*vfs, &manifest, &whole);
    let storage = open(&vfs).unwrap();
    assert_eq!(storage.snapshot().sequence().get(), 1);
    storage.close().unwrap();
    assert_eq!(contents(&*vfs), model);
}

/// Recovery points `CURRENT` at its new manifest before it creates the WAL
/// segment that manifest names, so a crash between the two leaves that
/// segment missing with none after it. That database lost nothing, and
/// opens.
#[test]
fn a_log_segment_never_created_with_none_after_it_opens() {
    let vfs = Arc::new(MemVfs::new());
    let mut model = Vec::new();
    let storage = open(&vfs).unwrap();
    commit(
        &storage,
        &mut model,
        &[("a", Some("1"))],
        SyncPolicy::Always,
    );
    storage.close().unwrap();
    // The reopen flushes the commit to `000003.sst`, and its manifest names
    // `000004.wal`.
    open(&vfs).unwrap().close().unwrap();
    assert_eq!(
        names(&*vfs),
        [
            "000003.sst",
            "000004.wal",
            "CURRENT",
            "IDENTITY",
            "LOCK",
            "MANIFEST-000005",
            "tmp"
        ]
    );
    vfs.remove(&dir().join("000004.wal")).unwrap();

    let (opened, logs) = log::capture(|| open(&vfs));
    let storage = opened.unwrap();
    assert_eq!(logged(&logs, Level::Warn), Vec::<&str>::new());
    assert_eq!(storage.snapshot().sequence().get(), 1);
    storage.close().unwrap();
    assert_eq!(contents(&*vfs), model);
}

#[test]
fn a_database_with_no_current_but_an_identity_keeps_its_id() {
    let vfs = Arc::new(MemVfs::new());
    let id = Id::from_u128(0x1D);
    vfs.create_dir_all(dir()).unwrap();
    softshell_storage::manifest::write_identity(&*vfs, dir(), id).unwrap();
    open(&vfs).unwrap().close().unwrap();
    assert_eq!(read_identity(&*vfs, dir()).unwrap(), id);
}

/// Every operation an open does, up to the sixth of each kind.
fn failure_points() -> Vec<(OpKind, u64)> {
    let kinds = [
        OpKind::CreateDirAll,
        OpKind::LockExclusive,
        OpKind::ListDir,
        OpKind::OpenRead,
        OpKind::ReadExactAt,
        OpKind::CreateNew,
        OpKind::Append,
        OpKind::SyncData,
        OpKind::RenameDurable,
        OpKind::SyncDir,
        OpKind::Remove,
        OpKind::OpenAppend,
    ];
    kinds
        .into_iter()
        .flat_map(|op| (1..=6).map(move |nth| (op, nth)))
        .collect()
}

/// Opens with the `nth` operation of kind `op` failing, then crashes, and
/// returns whether the open failed.
fn open_cut_short(vfs: &Arc<FaultVfs>, op: OpKind, nth: u64) -> bool {
    vfs.fail_at(op, nth, io::ErrorKind::Other);
    let failed = match log::capture(|| open(vfs)).0 {
        Ok(storage) => {
            storage.close().expect("an open that succeeded closes");
            false
        }
        Err(error) => {
            assert!(
                matches!(&error, StorageError::Io(err) if err.op() == op),
                "{op:?} {nth}: {error:?}"
            );
            true
        }
    };
    vfs.crash(Tear::DropAll).expect("the crash succeeds");
    failed
}

#[test]
fn a_first_open_cut_short_opens_again() {
    for profile in [DirProfile::Unix, DirProfile::Ntfs] {
        let mut fired = Vec::new();
        for (op, nth) in failure_points() {
            let vfs = fault_vfs(profile);
            if !open_cut_short(&vfs, op, nth) {
                continue;
            }
            if !fired.contains(&op) {
                fired.push(op);
            }
            let (storage, _) = log::capture(|| open(&vfs));
            let storage = storage.unwrap_or_else(|err| panic!("{profile:?} {op:?} {nth}: {err:?}"));
            let mut model = Vec::new();
            commit(
                &storage,
                &mut model,
                &[("a", Some("1"))],
                SyncPolicy::Always,
            );
            storage.close().unwrap();
            let (storage, _) = log::capture(|| open(&vfs));
            assert_eq!(contents(&*vfs), model, "{profile:?} {op:?} {nth}");
            storage.unwrap().close().unwrap();
        }
        // A new database is never read, and nothing in it is deleted.
        assert_eq!(
            fired,
            [
                OpKind::CreateDirAll,
                OpKind::LockExclusive,
                OpKind::ListDir,
                OpKind::CreateNew,
                OpKind::Append,
                OpKind::SyncData,
                OpKind::RenameDurable,
                OpKind::SyncDir,
                OpKind::OpenAppend,
            ]
        );
    }
}

#[test]
fn a_reopen_cut_short_loses_no_commit() {
    for profile in [DirProfile::Unix, DirProfile::Ntfs] {
        let mut fired = Vec::new();
        for (op, nth) in failure_points() {
            let vfs = fault_vfs(profile);
            let mut model = Vec::new();
            let storage = open(&vfs).unwrap();
            commit(
                &storage,
                &mut model,
                &[("a", Some("1"))],
                SyncPolicy::Always,
            );
            commit(&storage, &mut model, &[("b", None)], SyncPolicy::Always);
            storage.close().unwrap();
            if !open_cut_short(&vfs, op, nth) {
                continue;
            }
            if !fired.contains(&op) {
                fired.push(op);
            }
            let (storage, _) = log::capture(|| open(&vfs));
            let storage = storage.unwrap_or_else(|err| panic!("{profile:?} {op:?} {nth}: {err:?}"));
            assert_eq!(contents(&*vfs), model, "{profile:?} {op:?} {nth}");
            assert_eq!(storage.snapshot().sequence().get(), 2);
            storage.close().unwrap();
        }
        assert_eq!(
            fired,
            failure_points()
                .iter()
                .map(|&(op, _)| op)
                .fold(Vec::new(), |mut kinds, op| {
                    if !kinds.contains(&op) {
                        kinds.push(op);
                    }
                    kinds
                })
        );
    }
}
