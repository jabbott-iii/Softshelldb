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

//! `corruption`: every byte of every file of a database changed in turn,
//! then the database opened and read.
//!
//! The engine writes three databases, and the test keeps each one's files
//! as an image: one closed cleanly, with an SST file, a manifest, and a WAL
//! segment that holds commits; one whose flush failed, which keeps an
//! earlier WAL segment that holds commits beside a newest one that holds
//! none; and one closed right after a flush, whose manifest alone records
//! where its commits are. Each byte of each file, `LOCK` aside, is changed
//! with three masks, in a fresh copy of the image, which is then opened and
//! read in full.
//!
//! Each change must be found, and must never be read as data (invariant 5
//! in `docs/subsystems/storage-engine.md`). Either the open fails with
//! `Corruption`; or it succeeds, and a read fails with `Corruption` while
//! every value read before it is right; or the open drops a torn tail of
//! the changed file, logs it, and recovers a prefix of the commit order.
//! Only the newest WAL segment and the manifest may end in a torn tail. A
//! torn WAL segment may lose only the commits it holds, and a torn manifest
//! edit none, because a flush syncs its edit before it removes the WAL
//! segments that hold the edit's commits. A database recovered past a torn
//! tail must reopen as it is, with no warning.

use std::collections::BTreeMap;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;

use softshell_core::error::Chain;
use softshell_core::limits::Limits;
use softshell_core::log::{self, Level};
use softshell_platform::fault::{DirProfile, FaultVfs};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{OpKind, Vfs};
use softshell_storage::batch::WriteBatch;
use softshell_storage::check::CheckReport;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::db::{Storage, StorageOptions};
use softshell_storage::error::StorageError;
use softshell_storage::iter::{Direction, KeyRange};

/// The database's directory.
const DIR: &str = "db";

/// What each byte is XORed with, one at a time: its lowest bit, its
/// highest, and all eight.
const MASKS: [u8; 3] = [0x01, 0x80, 0xFF];

/// The commits both images hold, in order. The values repeat themselves,
/// so SLZ compresses the SST file's data block.
const COMMITS: [&[(&str, Option<&str>)]; 4] = [
    &[
        ("apple", Some("red apple, red apple, red apple, red apple")),
        (
            "banana",
            Some("yellow banana, yellow banana, yellow banana"),
        ),
    ],
    &[
        ("cherry", Some("dark cherry, dark cherry, dark cherry")),
        ("apple", None),
    ],
    &[
        (
            "date",
            Some("brown date, brown date, brown date, brown date"),
        ),
        ("banana", Some("green banana, green banana, green banana")),
    ],
    &[
        ("cherry", None),
        ("elder", Some("black elder, black elder, black elder")),
    ],
];

/// A key no commit writes.
const ABSENT: &[u8] = b"fig";

/// Each key's value.
type State = BTreeMap<Vec<u8>, Vec<u8>>;

/// The key and value of each entry a scan yields, in order.
type Entries = Vec<(Vec<u8>, Vec<u8>)>;

/// The state after each commit, by the commit's last sequence number, from
/// the empty state at 0.
fn states() -> BTreeMap<u64, State> {
    let mut state = State::new();
    let mut states = BTreeMap::from([(0, State::new())]);
    let mut last = 0;
    for commit in COMMITS {
        for &(key, value) in commit {
            match value {
                Some(value) => state.insert(key.into(), value.into()),
                None => state.remove(key.as_bytes()),
            };
        }
        last += u64::try_from(commit.len()).expect("a commit holds two writes");
        states.insert(last, state.clone());
    }
    states
}

/// Every key a commit writes, and one none does.
fn keys() -> Vec<Vec<u8>> {
    let mut keys: Vec<Vec<u8>> = COMMITS
        .iter()
        .flat_map(|commit| commit.iter().map(|&(key, _)| key.as_bytes().to_vec()))
        .collect();
    keys.push(ABSENT.to_vec());
    keys.sort();
    keys.dedup();
    keys
}

fn dir() -> &'static Path {
    Path::new(DIR)
}

fn open(vfs: &Arc<impl Vfs>) -> Result<Storage, StorageError> {
    let vfs: Arc<dyn Vfs> = vfs.clone();
    Storage::open(vfs, dir(), StorageOptions::default())
}

/// Commits `COMMITS[n]` under `Always`.
fn commit(storage: &Storage, n: usize) {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for &(key, value) in COMMITS[n] {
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

/// A database's files, by name. Its `tmp/` directory is empty.
struct Image {
    name: &'static str,
    files: BTreeMap<String, Vec<u8>>,
    /// The last sequence number that isn't in the newest WAL segment, which
    /// a torn tail there may lose.
    before_newest_wal: u64,
}

impl Image {
    /// The files in `vfs`'s database directory.
    fn new(name: &'static str, vfs: &dyn Vfs, before_newest_wal: u64) -> Self {
        let mut files = BTreeMap::new();
        for name in vfs.list_dir(dir()).expect("the directory lists") {
            let name = name.into_string().expect("the engine's names are UTF-8");
            if name == "tmp" {
                assert!(
                    vfs.list_dir(&dir().join("tmp"))
                        .expect("`tmp/` lists")
                        .is_empty(),
                    "`tmp/` is empty"
                );
                continue;
            }
            let file = vfs.open_read(&dir().join(&name)).expect("the file opens");
            let mut bytes = vec![0; usize::try_from(file.len()).expect("a test file fits")];
            file.read_exact_at(0, &mut bytes).expect("the file reads");
            files.insert(name, bytes);
        }
        Self {
            name,
            files,
            before_newest_wal,
        }
    }

    /// The names that end with `suffix`.
    fn named(&self, suffix: &str) -> Vec<&str> {
        self.files
            .keys()
            .filter(|name| name.ends_with(suffix))
            .map(String::as_str)
            .collect()
    }

    /// A copy of the image in a new `MemVfs`, with byte `at` of `file`
    /// XORed with `mask`.
    fn load(&self, file: &str, at: usize, mask: u8) -> Arc<MemVfs> {
        let vfs = Arc::new(MemVfs::new());
        vfs.create_dir_all(&dir().join("tmp"))
            .expect("the directories are made");
        for (name, bytes) in &self.files {
            let mut bytes = bytes.clone();
            if name == file {
                bytes[at] ^= mask;
            }
            vfs.create_new(&dir().join(name))
                .expect("the file is created")
                .append(&bytes)
                .expect("the file is written");
        }
        vfs
    }
}

/// A database closed after commits 0 and 1, a flush, and commits 2 and 3:
/// an SST file holds the first two, and the only WAL segment the last two.
fn closed() -> Image {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs).expect("a new database opens");
    commit(&storage, 0);
    commit(&storage, 1);
    storage.flush().expect("the flush succeeds");
    commit(&storage, 2);
    commit(&storage, 3);
    storage.close().expect("the database closes");
    let image = Image::new("a closed database", &*vfs, 4);
    assert_eq!(image.named(".sst").len(), 1, "{:?}", image.files.keys());
    assert_eq!(image.named(".wal").len(), 1, "{:?}", image.files.keys());
    image
}

/// A database whose second flush failed to create its SST file: an SST
/// file holds commits 0 and 1, an earlier WAL segment commits 2 and 3, and
/// the newest WAL segment none.
fn failed_flush() -> Image {
    let vfs = Arc::new(FaultVfs::new(MemVfs::new(), DirProfile::Unix));
    let storage = open(&vfs).expect("a new database opens");
    commit(&storage, 0);
    commit(&storage, 1);
    storage.flush().expect("the flush succeeds");
    commit(&storage, 2);
    commit(&storage, 3);
    // The flush creates the new WAL segment, then its SST file.
    vfs.fail_at(OpKind::CreateNew, 2, io::ErrorKind::Other);
    match storage.flush() {
        Err(StorageError::Io(error)) if error.op() == OpKind::CreateNew => {}
        other => panic!("expected the flush to fail creating its SST file, got {other:?}"),
    }
    drop(storage);
    let image = Image::new("a database after a failed flush", &*vfs, 8);
    assert_eq!(image.named(".sst").len(), 1, "{:?}", image.files.keys());
    assert_eq!(image.named(".wal").len(), 2, "{:?}", image.files.keys());
    image
}

/// How a change was found.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// The open failed with `Corruption`.
    AtOpen,
    /// A read failed with `Corruption`.
    ByRead,
    /// The open dropped a torn tail.
    TornTail,
}

/// A database closed right after a flush of all four commits: the SST file
/// holds them, the WAL segment that held them is gone, and the only one
/// left holds none. The manifest's last edit, the flush's, is all that
/// records them.
fn flushed() -> Image {
    let vfs = Arc::new(MemVfs::new());
    let storage = open(&vfs).expect("a new database opens");
    for n in 0..COMMITS.len() {
        commit(&storage, n);
    }
    storage.flush().expect("the flush succeeds");
    storage.close().expect("the database closes");
    let image = Image::new("a database closed after a flush", &*vfs, 8);
    assert_eq!(image.named(".sst").len(), 1, "{:?}", image.files.keys());
    assert_eq!(image.named(".wal").len(), 1, "{:?}", image.files.keys());
    image
}

/// Opens `vfs`, which holds `image` with byte `at` of `file` changed,
/// checks it, reads everything, and returns how the change was found.
fn open_changed(image: &Image, vfs: &Arc<MemVfs>, file: &str, at: usize) -> Result<Found, String> {
    let states = states();
    let (last, full) = states.last_key_value().expect("there are commits");
    let (opened, logs) = log::capture(|| open(vfs));
    let storage = match opened {
        Ok(storage) => storage,
        Err(StorageError::Corruption { .. }) => return Ok(Found::AtOpen),
        Err(error) => return Err(format!("the open failed with {error:?}, not `Corruption`")),
    };
    let torn = torn_tail(&logs, file)?;
    let report = storage.check();
    if torn {
        if !report.is_sound() {
            return Err(format!("after a torn tail, the check found {report}"));
        }
    } else {
        reports_the_change(&report, file, at)?;
    }
    let recovered = storage.snapshot().sequence().get();
    let state = if torn {
        newest_wal_only(image, file, recovered, *last)?;
        states.get(&recovered).ok_or_else(|| {
            format!("recovered through sequence {recovered}, which ends no commit")
        })?
    } else if recovered == *last {
        full
    } else {
        return Err(format!(
            "recovered through sequence {recovered}, not {last}, and logged no torn tail"
        ));
    };
    let damaged = read(&storage, state)?;
    storage
        .close()
        .map_err(|err| format!("the close failed: {}", Chain::new(&err)))?;
    match (torn, damaged) {
        (false, false) => Err("the change went unnoticed".to_owned()),
        (false, true) => Ok(Found::ByRead),
        (true, true) => Err("a torn tail was dropped, and a read still failed".to_owned()),
        (true, false) => {
            reopen(vfs, recovered, state).map_err(|err| format!("after a torn tail: {err}"))?;
            Ok(Found::TornTail)
        }
    }
}

/// Checks that `report` holds one problem or more, and that each is
/// corruption of `file` at or before byte `at`, where it was changed.
fn reports_the_change(report: &CheckReport, file: &str, at: usize) -> Result<(), String> {
    let path = dir().join(file);
    let at = u64::try_from(at).expect("a test file's offsets fit a u64");
    if report.is_sound() {
        return Err(format!("the check found nothing: {report}"));
    }
    for problem in &report.problems {
        match problem {
            StorageError::Corruption {
                file: found,
                offset,
                ..
            } if *found == path && *offset <= at => {}
            other => {
                return Err(format!(
                    "the check reported {}, not corruption of {file} at or before byte {at}",
                    Chain::new(other)
                ));
            }
        }
    }
    Ok(())
}

/// Whether a record is a warning or an error.
fn is_warning(entry: &log::Entry) -> bool {
    matches!(entry.level, Level::Warn | Level::Error)
}

/// Whether the open logged that it dropped a torn tail of `file`. Any other
/// warning is an error.
fn torn_tail(logs: &[log::Entry], file: &str) -> Result<bool, String> {
    let path = dir().join(file);
    let torn_wal = format!(
        "WAL segment {} ends in a torn tail at offset ",
        path.display()
    );
    let torn_edit = format!("manifest {} ends in a torn edit at offset ", path.display());
    let warnings: Vec<&str> = logs
        .iter()
        .filter(|entry| is_warning(entry))
        .map(|entry| entry.message.as_str())
        .collect();
    match warnings.as_slice() {
        [] => Ok(false),
        [warning] if warning.starts_with(&torn_wal) || warning.starts_with(&torn_edit) => Ok(true),
        _ => Err(format!("the open logged {warnings:?}")),
    }
}

/// Checks that a torn tail of `file` lost nothing but commits of the newest
/// WAL segment: a database recovered through sequence `recovered` whose
/// last commit is `last`. A torn manifest edit loses no commit, because the
/// WAL segments that hold its commits stay until the edit is synced.
fn newest_wal_only(image: &Image, file: &str, recovered: u64, last: u64) -> Result<(), String> {
    let wals = image.named(".wal");
    if file.starts_with("MANIFEST-") {
        if recovered != last {
            return Err(format!(
                "a torn edit of {file} lost the commits after sequence {recovered}"
            ));
        }
        return Ok(());
    }
    if wals.last() != Some(&file) {
        return Err(format!(
            "{file} ended in a torn tail, but it isn't the newest WAL segment"
        ));
    }
    if recovered < image.before_newest_wal {
        return Err(format!(
            "a torn tail of {file} lost commits through sequence {}, which it doesn't hold",
            image.before_newest_wal
        ));
    }
    Ok(())
}

/// Reads `storage` in full: scans forward and in reverse, and a point read
/// of each key. Returns whether a read failed with `Corruption`. Every
/// value read must be `state`'s, and a scan that fails must have read a
/// prefix of `state` first.
fn read(storage: &Storage, state: &State) -> Result<bool, String> {
    let at = storage.snapshot();
    let mut damaged = false;
    for direction in [Direction::Forward, Direction::Reverse] {
        let mut expected: Entries = state
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if direction == Direction::Reverse {
            expected.reverse();
        }
        let mut found = Entries::new();
        let mut failure = None;
        match storage.iter(KeyRange::all(), &at, direction) {
            Ok(iter) => {
                for item in iter {
                    match item {
                        Ok(entry) => found.push(entry),
                        Err(error) => {
                            failure = Some(error);
                            break;
                        }
                    }
                }
            }
            Err(error) => failure = Some(error),
        }
        match failure {
            None if found == expected => {}
            Some(StorageError::Corruption { .. }) if expected.starts_with(&found) => damaged = true,
            None | Some(StorageError::Corruption { .. }) => {
                return Err(format!(
                    "a {direction:?} scan read {}, expected {}",
                    describe(&found),
                    describe(&expected)
                ));
            }
            Some(error) => return Err(format!("a {direction:?} scan failed with {error:?}")),
        }
    }
    for key in keys() {
        match storage.get(&key, &at) {
            Ok(found) if found.as_ref() == state.get(&key) => {}
            Ok(found) => {
                return Err(format!(
                    "get `{}` read {} bytes, expected {:?} bytes",
                    key.escape_ascii(),
                    found.map_or(0, |value| value.len()),
                    state.get(&key).map(Vec::len)
                ));
            }
            Err(StorageError::Corruption { .. }) => damaged = true,
            Err(error) => {
                return Err(format!(
                    "get `{}` failed with {error:?}",
                    key.escape_ascii()
                ));
            }
        }
    }
    Ok(damaged)
}

/// The keys of `entries` and their values' lengths, for a failure report.
fn describe(entries: &Entries) -> String {
    let parts: Vec<String> = entries
        .iter()
        .map(|(key, value)| format!("`{}` ({} bytes)", key.escape_ascii(), value.len()))
        .collect();
    format!("[{}]", parts.join(", "))
}

/// Opens a database recovered past a torn tail again: it must log no
/// warning, and read as `state`, through sequence `recovered`.
fn reopen(vfs: &Arc<MemVfs>, recovered: u64, state: &State) -> Result<(), String> {
    let (opened, logs) = log::capture(|| open(vfs));
    let storage = opened.map_err(|err| format!("the reopen failed: {}", Chain::new(&err)))?;
    if logs.iter().any(is_warning) {
        return Err(format!("the reopen logged {logs:?}"));
    }
    let sequence = storage.snapshot().sequence().get();
    if sequence != recovered {
        return Err(format!(
            "the reopen recovered through sequence {sequence}, not {recovered}"
        ));
    }
    if read(&storage, state)? {
        return Err("a read failed after the reopen".to_owned());
    }
    storage
        .close()
        .map_err(|err| format!("the close failed: {}", Chain::new(&err)))
}

/// Changes each byte of each file of `image` with each mask, and returns a
/// report of every change not handled as `open_changed` requires.
fn flip_every_byte(image: &Image) -> Vec<String> {
    let mut failures = Vec::new();
    for (file, bytes) in &image.files {
        if file == "LOCK" {
            assert!(bytes.is_empty(), "`LOCK` holds no data and is never read");
            continue;
        }
        for at in 0..bytes.len() {
            for mask in MASKS {
                let vfs = image.load(file, at, mask);
                let result = catch_unwind(AssertUnwindSafe(|| open_changed(image, &vfs, file, at)))
                    .unwrap_or_else(|_| Err("it panicked".to_owned()));
                if let Err(error) = result {
                    failures.push(format!(
                        "{}: {file}, byte {at} of {} XOR {mask:#04x}: {error}",
                        image.name,
                        bytes.len()
                    ));
                }
            }
        }
    }
    failures
}

#[test]
fn each_image_opens_with_every_commit() {
    let states = states();
    let full = states.last_key_value().expect("there are commits").1;
    for image in [closed(), failed_flush(), flushed()] {
        let vfs = image.load("", 0, 0);
        let (opened, logs) = log::capture(|| open(&vfs));
        let storage = opened.expect("the image opens");
        assert!(!logs.iter().any(is_warning), "{}: {logs:?}", image.name);
        assert_eq!(storage.snapshot().sequence().get(), 8, "{}", image.name);
        let report = storage.check();
        assert!(report.is_sound(), "{}: {report}", image.name);
        assert_eq!(read(&storage, full), Ok(false), "{}", image.name);
        storage.close().expect("the database closes");
    }
}

#[test]
fn every_changed_byte_of_a_closed_database_is_found() {
    let failures = flip_every_byte(&closed());
    assert!(
        failures.is_empty(),
        "{} changes went wrong:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn every_changed_byte_after_a_failed_flush_is_found() {
    let failures = flip_every_byte(&failed_flush());
    assert!(
        failures.is_empty(),
        "{} changes went wrong:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn every_changed_byte_after_a_last_flush_is_found() {
    let failures = flip_every_byte(&flushed());
    assert!(
        failures.is_empty(),
        "{} changes went wrong:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// The images' files, so a failure report can name them: the tests above
/// reach every one.
#[test]
fn the_images_hold_every_file_type() {
    let expected = |wals: usize| {
        let mut kinds = vec!["CURRENT", "IDENTITY", "LOCK", "MANIFEST-", ".sst"];
        kinds.extend(std::iter::repeat_n(".wal", wals));
        kinds.sort_unstable();
        kinds
    };
    for (image, wals) in [(closed(), 1), (failed_flush(), 2), (flushed(), 1)] {
        let mut kinds: Vec<&str> = image
            .files
            .keys()
            .map(|name| {
                ["CURRENT", "IDENTITY", "LOCK", "MANIFEST-", ".sst", ".wal"]
                    .into_iter()
                    .find(|kind| name.starts_with(kind) || name.ends_with(kind))
                    .unwrap_or_else(|| panic!("{}: an unexpected file {name}", image.name))
            })
            .collect();
        kinds.sort_unstable();
        assert_eq!(kinds, expected(wals), "{}", image.name);
    }
}

/// Each way a change is found, once: a changed `IDENTITY` fails the open,
/// a changed SST file fails a read, and a changed last byte of the only WAL
/// segment is a torn tail.
#[test]
fn a_change_is_found_at_open_by_a_read_or_as_a_torn_tail() {
    let image = closed();
    let file_named = |suffix: &str| image.named(suffix)[0].to_owned();
    let cases = [
        ("IDENTITY".to_owned(), Found::AtOpen),
        (file_named(".sst"), Found::ByRead),
        (file_named(".wal"), Found::TornTail),
    ];
    for (file, expected) in cases {
        let last = image.files[&file].len() - 1;
        let vfs = image.load(&file, last, 0xFF);
        assert_eq!(
            open_changed(&image, &vfs, &file, last),
            Ok(expected),
            "{file}"
        );
    }
}
