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

//! `Storage::check`: a sound database checks sound, during writes too, and
//! each kind of damage to an open database's files is reported, naming the
//! file and the offset, with every other problem the check finds.
//!
//! `tests/corruption.rs` changes every byte of every file and requires the
//! check to report each change that the open lets through; these tests
//! name each kind of damage, and what the check must report for it.

use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::Vfs;
use softshell_storage::batch::WriteBatch;
use softshell_storage::check::CheckReport;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{Storage, StorageOptions};
use softshell_storage::error::{CorruptionDetail, StorageError};
use softshell_storage::iter::KeyRange;
use softshell_storage::manifest::{CURRENT_FILE, IDENTITY_FILE, read_identity, write_identity};

const DIR: &str = "db";

fn dir() -> &'static Path {
    Path::new(DIR)
}

fn open(vfs: &Arc<MemVfs>, options: StorageOptions) -> Storage {
    let vfs: Arc<dyn Vfs> = vfs.clone();
    Storage::open(vfs, dir(), options).expect("the database opens")
}

/// Options under which only the test's own calls flush and compact.
fn inline() -> StorageOptions {
    let mut options = StorageOptions::default();
    options.background = BackgroundMode::Inline;
    options
}

/// Commits puts of `keys`, each with a value of `key` repeated, under
/// `Always`.
fn commit(storage: &Storage, keys: &[&str]) {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for key in keys {
        batch
            .put(key.as_bytes(), key.repeat(8).as_bytes())
            .expect("short keys and values fit the default limits");
    }
    storage
        .write(batch, SyncPolicy::Always)
        .expect("the commit succeeds");
}

/// The names in the database directory that end with `suffix`, sorted.
fn named(vfs: &MemVfs, suffix: &str) -> Vec<PathBuf> {
    let mut names: Vec<PathBuf> = vfs
        .list_dir(dir())
        .expect("the directory lists")
        .into_iter()
        .map(|name| name.into_string().expect("the engine's names are UTF-8"))
        .filter(|name| name.ends_with(suffix))
        .map(|name| dir().join(name))
        .collect();
    names.sort();
    names
}

/// The one file whose name ends with `suffix`.
fn only(vfs: &MemVfs, suffix: &str) -> PathBuf {
    match named(vfs, suffix).as_slice() {
        [path] => path.clone(),
        other => panic!("expected one {suffix} file, found {other:?}"),
    }
}

fn file_bytes(vfs: &MemVfs, path: &Path) -> Vec<u8> {
    let file = vfs.open_read(path).expect("the file opens");
    let mut bytes = vec![0; usize::try_from(file.len()).expect("a test file fits")];
    file.read_exact_at(0, &mut bytes).expect("the file reads");
    bytes
}

/// Replaces the file at `path` with `bytes`, while the database is open.
fn replace_file(vfs: &MemVfs, path: &Path, bytes: &[u8]) {
    vfs.remove(path).expect("the file is removed");
    vfs.create_new(path)
        .expect("the file is created")
        .append(bytes)
        .expect("the file is written");
}

/// XORs byte `at` of the file at `path` with `mask`.
fn change_byte(vfs: &MemVfs, path: &Path, at: usize, mask: u8) {
    let mut bytes = file_bytes(vfs, path);
    bytes[at] ^= mask;
    replace_file(vfs, path, &bytes);
}

/// The file, offset, and detail of `problem`, which must be corruption.
fn corruption(problem: &StorageError) -> (&Path, u64, &CorruptionDetail) {
    match problem {
        StorageError::Corruption {
            file,
            offset,
            detail,
        } => (file, *offset, detail),
        other => panic!("expected corruption, got {other:?}"),
    }
}

/// The report's one problem.
fn one_problem(report: &CheckReport) -> &StorageError {
    match report.problems.as_slice() {
        [problem] => problem,
        _ => panic!("expected one problem: {report}"),
    }
}

#[test]
fn a_sound_database_checks_sound_and_counts_what_it_read() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    commit(&storage, &["a", "b"]);
    commit(&storage, &["c", "d"]);
    commit(&storage, &["a"]);
    storage.flush().expect("the flush succeeds");
    commit(&storage, &["e"]);
    commit(&storage, &["b", "f"]);
    let report = storage.check();
    assert!(report.is_sound(), "{report}");
    // One SST file of 5 versions in one block; the new manifest's snapshot
    // edit and the flush's; and the WAL segment since the flush, with its
    // 2 batches.
    assert_eq!(
        (
            report.tables,
            report.data_blocks,
            report.entries,
            report.manifest_edits,
            report.wal_segments,
            report.wal_batches
        ),
        (1, 1, 5, 2, 1, 2)
    );
    storage.close().expect("the database closes");
}

#[test]
fn a_new_database_checks_sound() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    let report = storage.check();
    assert!(report.is_sound(), "{report}");
    assert_eq!(
        (report.tables, report.wal_segments, report.wal_batches),
        (0, 1, 0)
    );
}

#[test]
fn a_database_checks_sound_while_commits_flushes_and_compactions_go_on() {
    let vfs = Arc::new(MemVfs::new());
    let mut options = StorageOptions::default();
    options.memtable_bytes = 512;
    options.target_file_bytes = 1024;
    options.l1_target_bytes = NonZeroU64::new(4096).expect("4096 isn't 0");
    options.l0_compaction_trigger = NonZeroUsize::new(2).expect("2 isn't 0");
    let storage = Arc::new(open(&vfs, options));
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let storage = Arc::clone(&storage);
        let done = Arc::clone(&done);
        thread::spawn(move || {
            for round in 0..600_u32 {
                commit(&storage, &[&format!("k{:03}", round % 50)]);
            }
            done.store(true, Ordering::Release);
        })
    };
    let mut checks = 0_u32;
    let mut tables = 0;
    while !done.load(Ordering::Acquire) || checks < 3 {
        let report = storage.check();
        assert!(report.is_sound(), "check {checks}: {report}");
        tables = tables.max(report.tables);
        checks += 1;
    }
    writer.join().expect("the writer doesn't panic");
    // The writes flushed and compacted while the checks ran.
    assert!(tables > 1, "the checks read at most {tables} SST files");
    let report = storage.check();
    assert!(report.is_sound(), "{report}");
}

#[test]
fn a_changed_data_block_that_no_read_reached_is_reported() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    commit(&storage, &["a", "b", "c"]);
    storage.flush().expect("the flush succeeds");
    let table = only(&vfs, ".sst");
    change_byte(&vfs, &table, 3, 0x01);
    let report = storage.check();
    let (file, offset, detail) = corruption(one_problem(&report));
    assert_eq!((file, offset), (table.as_path(), 0));
    assert!(
        matches!(
            detail,
            CorruptionDetail::Sst(softshell_storage::sst::SstError::BlockChecksum { .. })
        ),
        "{detail:?}"
    );
    assert_eq!((report.tables, report.data_blocks), (1, 0));
}

#[test]
fn a_missing_sst_file_is_reported_and_the_rest_are_read() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    commit(&storage, &["a"]);
    storage.flush().expect("the flush succeeds");
    commit(&storage, &["b"]);
    storage.flush().expect("the flush succeeds");
    let tables = named(&vfs, ".sst");
    assert_eq!(tables.len(), 2, "{tables:?}");
    vfs.remove(&tables[0]).expect("the file is removed");
    let report = storage.check();
    assert_eq!(
        corruption(one_problem(&report)),
        (tables[0].as_path(), 0, &CorruptionDetail::MissingFile)
    );
    assert_eq!(report.tables, 1);
}

#[test]
fn an_sst_file_that_is_not_the_one_the_manifest_lists_is_reported() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    commit(&storage, &["a"]);
    storage.flush().expect("the flush succeeds");
    commit(&storage, &["b"]);
    storage.flush().expect("the flush succeeds");
    let tables = named(&vfs, ".sst");
    let (first, second) = (file_bytes(&vfs, &tables[0]), file_bytes(&vfs, &tables[1]));
    // Two whole SST files, each where the other belongs: their blocks read,
    // but their keys and sequence numbers aren't the manifest's.
    replace_file(&vfs, &tables[0], &second);
    replace_file(&vfs, &tables[1], &first);
    let report = storage.check();
    let found: Vec<_> = report.problems.iter().map(corruption).collect();
    assert_eq!(
        found,
        [
            (
                tables[0].as_path(),
                0,
                &CorruptionDetail::DiffersFromManifest
            ),
            (
                tables[1].as_path(),
                0,
                &CorruptionDetail::DiffersFromManifest
            ),
        ],
        "{report}"
    );
    assert_eq!(report.data_blocks, 2);
}

#[test]
fn a_changed_wal_record_before_the_last_block_is_reported() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    commit(&storage, &["a"]);
    // 40 KiB of batches after it, so its record isn't in the segment's
    // last 32 KiB block, where damage reads as a torn tail.
    for n in 0..10 {
        let mut batch = WriteBatch::new(1 << 20, &Limits::default());
        batch
            .put(format!("big{n}").as_bytes(), &[b'v'; 4096])
            .expect("a 4 KiB value fits the default limits");
        storage
            .write(batch, SyncPolicy::Always)
            .expect("the commit succeeds");
    }
    let segment = only(&vfs, ".wal");
    let bytes = file_bytes(&vfs, &segment);
    // A byte of the first batch's value, `a` repeated 8 times.
    let at = bytes
        .windows(8)
        .position(|window| window == b"aaaaaaaa")
        .expect("the first batch's value is in the segment");
    change_byte(&vfs, &segment, at, 0x01);
    let report = storage.check();
    let (file, offset, _) = corruption(one_problem(&report));
    assert_eq!(file, segment);
    assert!(
        offset <= u64::try_from(at).expect("an offset fits"),
        "{report}"
    );
    assert_eq!((report.wal_segments, report.wal_batches), (1, 0));
}

#[test]
fn a_torn_tail_of_the_newest_wal_segment_is_no_problem() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    commit(&storage, &["a"]);
    commit(&storage, &["b"]);
    let segment = only(&vfs, ".wal");
    let bytes = file_bytes(&vfs, &segment);
    // Cut into the last batch, as a crash during its write would.
    replace_file(&vfs, &segment, &bytes[..bytes.len() - 3]);
    let report = storage.check();
    assert!(report.is_sound(), "{report}");
    assert_eq!(report.wal_batches, 1);
}

#[test]
fn a_changed_last_manifest_edit_is_reported_not_taken_for_a_torn_one() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    commit(&storage, &["a"]);
    storage.flush().expect("the flush succeeds");
    let manifest = manifest_path(&vfs);
    let last = file_bytes(&vfs, &manifest).len() - 1;
    change_byte(&vfs, &manifest, last, 0xFF);
    let report = storage.check();
    let (file, offset, _) = corruption(one_problem(&report));
    assert_eq!(file, manifest);
    assert!(
        offset <= u64::try_from(last).expect("an offset fits"),
        "{report}"
    );
}

#[test]
fn a_manifest_that_lacks_an_installed_edit_is_reported() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    let manifest = manifest_path(&vfs);
    let before = file_bytes(&vfs, &manifest);
    commit(&storage, &["a"]);
    storage.flush().expect("the flush succeeds");
    // The manifest as it was before the flush's edit, which the engine
    // installed.
    replace_file(&vfs, &manifest, &before);
    let report = storage.check();
    assert_eq!(
        corruption(one_problem(&report)),
        (
            manifest.as_path(),
            u64::try_from(before.len()).expect("a length fits"),
            &CorruptionDetail::DiffersFromManifest
        )
    );
}

#[test]
fn a_foreign_identity_and_a_missing_current_are_reported() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    let identity = dir().join(IDENTITY_FILE);
    let current = dir().join(CURRENT_FILE);
    let database = read_id(&vfs);
    let foreign = Id::from_u128(database.as_u128() ^ 1);
    vfs.remove(&identity).expect("`IDENTITY` is removed");
    write_identity(&*vfs, dir(), foreign).expect("`IDENTITY` is written");
    vfs.remove(&current).expect("`CURRENT` is removed");
    let report = storage.check();
    let found: Vec<_> = report.problems.iter().map(corruption).collect();
    assert_eq!(
        found,
        [
            (
                identity.as_path(),
                0,
                &CorruptionDetail::ForeignDatabase {
                    expected: database,
                    found: foreign,
                }
            ),
            (current.as_path(), 0, &CorruptionDetail::MissingFile),
        ],
        "{report}"
    );
    // The live manifest is still read.
    assert_eq!(report.manifest_edits, 1);
}

#[test]
fn a_report_lists_every_problem_it_finds() {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs, inline());
    commit(&storage, &["a"]);
    storage.flush().expect("the flush succeeds");
    commit(&storage, &["b"]);
    storage.flush().expect("the flush succeeds");
    commit(&storage, &["c"]);
    storage
        .compact_range(KeyRange::all())
        .expect("the compaction succeeds");
    commit(&storage, &["d"]);
    storage.flush().expect("the flush succeeds");
    let tables = named(&vfs, ".sst");
    assert_eq!(tables.len(), 2, "{tables:?}");
    vfs.remove(&tables[0]).expect("the file is removed");
    change_byte(&vfs, &tables[1], 3, 0x01);
    vfs.remove(&dir().join(CURRENT_FILE))
        .expect("`CURRENT` is removed");
    let report = storage.check();
    // `CURRENT`, then the level-0 file, the newest, then the compaction's.
    let files: Vec<&Path> = report.problems.iter().map(|p| corruption(p).0).collect();
    assert_eq!(
        files,
        [
            dir().join(CURRENT_FILE).as_path(),
            tables[1].as_path(),
            tables[0].as_path()
        ],
        "{report}"
    );
}

/// The path of the database's one manifest.
fn manifest_path(vfs: &MemVfs) -> PathBuf {
    let manifests: Vec<PathBuf> = named(vfs, "")
        .into_iter()
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("MANIFEST-"))
        })
        .collect();
    match manifests.as_slice() {
        [path] => path.clone(),
        other => panic!("expected one manifest, found {other:?}"),
    }
}

/// The database ID that `IDENTITY` holds.
fn read_id(vfs: &MemVfs) -> Id {
    read_identity(vfs, dir()).expect("`IDENTITY` reads")
}
