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

//! `crash_points`: a workload crashed by `FaultVfs` at its sync points,
//! then reopened.
//!
//! A sync point is an operation that makes something durable: a
//! `sync_data`, a `sync_dir`, or a `rename_durable`, and each directory
//! sync inside a `rename_durable`. To crash at one, a run fails that
//! operation, so it makes nothing durable, stops the workload at the error
//! it causes, and then crashes. Every sync before it took effect and none
//! after it ran, which is what a power loss just before the sync leaves.
//! One more point per workload crashes after the workload closed the
//! database.
//!
//! After each crash the database must reopen, and hold exactly the state
//! after some commit, so recovery restored a prefix of the commit order.
//! That prefix must include every commit that its sync policy promised
//! would survive a power loss by the time of the crash: under `Always`,
//! each commit acknowledged; under every policy, each commit before a
//! flush or a close that returned. It must not go past the last commit
//! the workload attempted. The reopened database must then take a new
//! commit and keep it across another reopen.
//!
//! One workload runs under each sync policy, and one more draws a policy
//! for each commit, so an `Always` commit's sync must cover the commits
//! before it. Each workload is crashed with both `FaultVfs` directory
//! profiles and both tears. By default the test
//! crashes a seeded sample of 64 of those points;
//! `SOFTSHELL_CRASH_POINTS=all` crashes every one, and `SOFTSHELL_SEED`
//! changes the workloads and the sample.
//!
//! `FaultVfs::fail_at` names an operation by its kind and its number among
//! the operations of that kind, so every run must make the same operations
//! in the same order up to its crash. The workloads keep it so: only
//! explicit flushes switch memtables, because the memtable never fills;
//! `Interval` commits wait an hour, so no background thread syncs while
//! the workload's thread runs; and flushes and compactions run on the
//! workload's thread, under `BackgroundMode::Inline`. A level-0 trigger of
//! 2 and a 256-byte level 1 make the second flush start compactions into
//! levels 1 and 2, so their syncs are crash points too. `write_path.rs`
//! tests the WAL syncer's timing.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use softshell_core::error::Chain;
use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing;
use softshell_platform::error::VfsError;
use softshell_platform::fault::{DirProfile, FaultVfs, Tear};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{FileLock, OpKind, RandomAccessFile, Vfs, WritableFile};
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{Storage, StorageOptions};
use softshell_storage::error::StorageError;
use softshell_storage::iter::{Direction, KeyRange};

/// The database's directory.
const DIR: &str = "db";

/// The environment variable that asks for every crash point.
const POINTS_VAR: &str = "SOFTSHELL_CRASH_POINTS";

/// How many crash points a run crashes, unless [`POINTS_VAR`] asks for
/// every one.
const SAMPLE: usize = 64;

/// The commits in each workload.
const COMMITS: u64 = 20;

/// The options of every open: flushes and compactions on the workload's
/// thread, and levels small enough that the workload compacts.
fn options() -> StorageOptions {
    let mut options = StorageOptions::default();
    options.background = BackgroundMode::Inline;
    options.l0_compaction_trigger = NonZeroUsize::new(2).expect("2 isn't 0");
    options.l1_target_bytes = NonZeroU64::new(256).expect("256 isn't 0");
    options
}

/// The explicit flushes in each workload, each after a commit.
const FLUSHES: usize = 3;

/// The distinct keys a workload writes.
const KEYS: u64 = 12;

/// An interval no test outlasts, so the WAL syncer never syncs.
const HOUR: Duration = Duration::from_secs(3600);

/// The sync policies of a workload's commits.
#[derive(Clone, Copy, Debug)]
enum Policies {
    /// Every commit under this one.
    Each(SyncPolicy),
    /// Each commit under one drawn at random, so commits that a later sync
    /// covers come before ones it doesn't, in one segment and across a
    /// switch.
    Mixed,
}

/// One workload runs under each.
const POLICIES: [Policies; 4] = [
    Policies::Each(SyncPolicy::Always),
    Policies::Each(SyncPolicy::Interval(HOUR)),
    Policies::Each(SyncPolicy::Never),
    Policies::Mixed,
];

const PROFILES: [DirProfile; 2] = [DirProfile::Unix, DirProfile::Ntfs];

const TEARS: [Tear; 2] = [
    Tear::DropAll,
    Tear::KeepAlignedPrefix {
        align: Tear::SECTOR,
    },
];

/// Each key's value.
type State = BTreeMap<Vec<u8>, Vec<u8>>;

/// A put of a key and a value, or a delete of a key with `None`.
type Write = (Vec<u8>, Option<Vec<u8>>);

#[derive(Debug)]
enum Step {
    /// Commit these writes as one batch, under this policy.
    Commit(Vec<Write>, SyncPolicy),
    /// Flush every commit so far.
    Flush,
}

#[derive(Debug)]
struct Workload {
    policies: Policies,
    steps: Vec<Step>,
    /// The state after each commit, by the commit's last sequence number,
    /// from the empty state at 0.
    states: BTreeMap<u64, State>,
    /// Every key the workload writes.
    keys: Vec<Vec<u8>>,
}

/// A workload of [`COMMITS`] random batches under `policies`, with
/// [`FLUSHES`] flushes among them.
fn workload(seed: u64, policies: Policies) -> Workload {
    let mut rng = Pcg32::new(seed, 0);
    let keys: Vec<Vec<u8>> = (0..KEYS)
        .map(|n| format!("key{n:02}").into_bytes())
        .collect();
    let mut flushes: Vec<u64> = (0..COMMITS).collect();
    rng.shuffle(&mut flushes);
    flushes.truncate(FLUSHES);

    let mut steps = Vec::new();
    let mut state = State::new();
    let mut states = BTreeMap::from([(0, State::new())]);
    let mut last = 0;
    for n in 0..COMMITS {
        let writes: Vec<Write> = (0..rng.range(1..5))
            .map(|_| {
                let key = &keys[index(rng.range(0..KEYS))];
                let value = (rng.range(0..4) != 0).then(|| value(&mut rng));
                (key.clone(), value)
            })
            .collect();
        for (key, value) in &writes {
            match value {
                Some(value) => state.insert(key.clone(), value.clone()),
                None => state.remove(key),
            };
        }
        last += count(&writes);
        states.insert(last, state.clone());
        let policy = match policies {
            Policies::Each(policy) => policy,
            Policies::Mixed => [
                SyncPolicy::Always,
                SyncPolicy::Interval(HOUR),
                SyncPolicy::Never,
            ][index(rng.range(0..3))],
        };
        steps.push(Step::Commit(writes, policy));
        if flushes.contains(&n) {
            steps.push(Step::Flush);
        }
    }
    Workload {
        policies,
        steps,
        states,
        keys,
    }
}

/// A random value: usually short, and now and then long enough that its
/// WAL record crosses a sector boundary, so a torn crash can cut it.
fn value(rng: &mut Pcg32) -> Vec<u8> {
    let len = if rng.range(0..5) == 0 {
        rng.range(400..1200)
    } else {
        rng.range(0..40)
    };
    (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect()
}

fn index(n: u64) -> usize {
    usize::try_from(n).expect("a test's index fits a usize")
}

fn count(writes: &[Write]) -> u64 {
    u64::try_from(writes.len()).expect("a batch holds a few writes")
}

fn batch(writes: &[Write]) -> WriteBatch {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for (key, value) in writes {
        match value {
            Some(value) => batch.put(key, value),
            None => batch.delete(key),
        }
        .expect("the workload's keys and values fit the default limits");
    }
    batch
}

/// What a run did before its crash.
#[derive(Debug)]
struct Outcome {
    /// The last sequence number that the policy promised would survive a
    /// power loss: every commit through it was acknowledged under
    /// `Always`, or came before a flush or a close that returned.
    durable: u64,
    /// The last sequence number that may have reached the WAL: the last
    /// commit acknowledged, or the one whose write failed.
    attempted: u64,
    /// The error that stopped the run, or `None` when the run closed the
    /// database.
    error: Option<StorageError>,
}

/// Opens a new database in `vfs`, runs `workload`, and closes the
/// database, stopping at the first error. A stopped run drops the
/// storage, whose writes the error halted, so it syncs nothing more, and
/// none of its threads outlives the run.
fn run(vfs: Arc<dyn Vfs>, workload: &Workload) -> Outcome {
    let storage = match Storage::open(vfs, Path::new(DIR), options()) {
        Ok(storage) => storage,
        Err(error) => {
            return Outcome {
                durable: 0,
                attempted: 0,
                error: Some(error),
            };
        }
    };
    let (mut durable, mut appended) = (0, 0);
    for step in &workload.steps {
        let failed = match step {
            Step::Commit(writes, policy) => {
                let last = appended + count(writes);
                match storage.write(batch(writes), *policy) {
                    Ok(sequence) => {
                        assert_eq!(
                            sequence.get(),
                            last,
                            "commits take consecutive sequence numbers"
                        );
                        appended = last;
                        if *policy == SyncPolicy::Always {
                            durable = last;
                        }
                        None
                    }
                    Err(error) => Some((last, error)),
                }
            }
            Step::Flush => match storage.flush() {
                Ok(()) => {
                    durable = appended;
                    None
                }
                Err(error) => Some((appended, error)),
            },
        };
        if let Some((attempted, error)) = failed {
            drop(storage);
            return Outcome {
                durable,
                attempted,
                error: Some(error),
            };
        }
    }
    match storage.close() {
        Ok(()) => Outcome {
            durable: appended,
            attempted: appended,
            error: None,
        },
        Err(error) => Outcome {
            durable,
            attempted: appended,
            error: Some(error),
        },
    }
}

/// A sync point, by the operation that `FaultVfs::fail_at` fails to crash
/// there.
#[derive(Clone, Debug)]
struct SyncPoint {
    op: OpKind,
    /// Which operation of its kind it is, counting from 1.
    nth: u64,
    /// What it syncs, for failure reports.
    what: String,
}

/// The sync points a [`Recorder`] has seen, in order.
#[derive(Default)]
struct SyncPoints(Mutex<Vec<SyncPoint>>);

impl SyncPoints {
    fn record(&self, op: OpKind, what: String) {
        let mut points = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let nth = points.iter().filter(|point| point.op == op).count() + 1;
        points.push(SyncPoint {
            op,
            nth: u64::try_from(nth).expect("a workload makes a few hundred syncs"),
            what,
        });
    }

    fn take(&self) -> Vec<SyncPoint> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// A `Vfs` over a `MemVfs` that records the sync points of what runs
/// through it, numbering each kind the way `FaultVfs` counts it.
struct Recorder {
    inner: MemVfs,
    points: Arc<SyncPoints>,
}

impl Recorder {
    fn wrap(&self, file: Box<dyn WritableFile>, path: &Path) -> Box<dyn WritableFile> {
        Box::new(RecordedFile {
            inner: file,
            path: path.to_path_buf(),
            points: Arc::clone(&self.points),
        })
    }
}

/// The directory a rename into or out of `path` syncs, as `FaultVfs`
/// names it.
fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => path,
    }
}

impl Vfs for Recorder {
    fn create_new(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        Ok(self.wrap(self.inner.create_new(path)?, path))
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        Ok(self.wrap(self.inner.open_append(path)?, path))
    }

    fn open_read(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>, VfsError> {
        self.inner.open_read(path)
    }

    fn remove(&self, path: &Path) -> Result<(), VfsError> {
        self.inner.remove(path)
    }

    /// One `RenameDurable`, then one `SyncDir` for the target's directory
    /// and one for the source's if that is another one, as `FaultVfs`
    /// counts them.
    fn rename_durable(&self, from: &Path, to: &Path) -> Result<(), VfsError> {
        self.points.record(
            OpKind::RenameDurable,
            format!("the rename of {} to {}", from.display(), to.display()),
        );
        let (to_dir, from_dir) = (parent(to), parent(from));
        self.points.record(
            OpKind::SyncDir,
            format!("the sync of {} in that rename", to_dir.display()),
        );
        if from_dir != to_dir {
            self.points.record(
                OpKind::SyncDir,
                format!("the sync of {} in that rename", from_dir.display()),
            );
        }
        self.inner.rename_durable(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> Result<(), VfsError> {
        self.points
            .record(OpKind::SyncDir, format!("a sync of {}", dir.display()));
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

/// A file opened through a [`Recorder`], which records its syncs.
struct RecordedFile {
    inner: Box<dyn WritableFile>,
    path: PathBuf,
    points: Arc<SyncPoints>,
}

impl WritableFile for RecordedFile {
    fn append(&mut self, bytes: &[u8]) -> Result<(), VfsError> {
        self.inner.append(bytes)
    }

    fn sync_data(&mut self) -> Result<(), VfsError> {
        self.points.record(
            OpKind::SyncData,
            format!(
                "a sync of {} at {} bytes",
                self.path.display(),
                self.inner.len()
            ),
        );
        self.inner.sync_data()
    }

    fn len(&self) -> u64 {
        self.inner.len()
    }
}

/// Every sync point of `workload`, in order, from a run without faults.
fn sync_points(workload: &Workload) -> Vec<SyncPoint> {
    let points = Arc::new(SyncPoints::default());
    let recorder = Recorder {
        inner: MemVfs::new(),
        points: Arc::clone(&points),
    };
    let outcome = run(Arc::new(recorder), workload);
    assert!(
        outcome.error.is_none(),
        "{:?}: the workload runs without a fault: {outcome:?}",
        workload.policies
    );
    points.take()
}

/// One crash to simulate.
struct CrashPoint<'a> {
    workload: &'a Workload,
    /// The sync point to fail, counting from 0, or `None` for a crash after
    /// the workload closed the database.
    index: Option<usize>,
    /// The workload's sync points.
    points: &'a [SyncPoint],
    profile: DirProfile,
    tear: Tear,
}

impl fmt::Display for CrashPoint<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?}, {:?}, {:?}: ",
            self.workload.policies, self.profile, self.tear
        )?;
        match self.index {
            Some(index) => {
                let point = &self.points[index];
                write!(
                    f,
                    "sync point {} of {}, {} ({:?} {})",
                    index + 1,
                    self.points.len(),
                    point.what,
                    point.op,
                    point.nth
                )
            }
            None => write!(f, "after the workload closed the database"),
        }
    }
}

/// The crash points to run: every one when [`POINTS_VAR`] is `all`, and
/// otherwise a sample of [`SAMPLE`] drawn from `seed`, in their order.
///
/// # Panics
///
/// If [`POINTS_VAR`] is set to anything but `all`.
fn choose<T>(points: Vec<T>, seed: u64) -> Vec<T> {
    match std::env::var_os(POINTS_VAR) {
        Some(value) if value == "all" => points,
        Some(value) => panic!("{POINTS_VAR} must be `all` or unset, not {value:?}"),
        None => {
            let mut order: Vec<usize> = (0..points.len()).collect();
            Pcg32::new(seed, 0).shuffle(&mut order);
            let mut chosen = vec![false; points.len()];
            for index in order.into_iter().take(SAMPLE) {
                chosen[index] = true;
            }
            points
                .into_iter()
                .zip(chosen)
                .filter_map(|(point, chosen)| chosen.then_some(point))
                .collect()
        }
    }
}

/// Runs the workload with a fault at the crash point, crashes, and checks
/// what the database recovers.
fn crash_at(point: &CrashPoint<'_>) -> Result<(), String> {
    let vfs = Arc::new(FaultVfs::new(MemVfs::new(), point.profile));
    let sync = point.index.map(|index| &point.points[index]);
    if let Some(sync) = sync {
        vfs.fail_at(sync.op, sync.nth, io::ErrorKind::Other);
    }
    let outcome = run(vfs.clone(), point.workload);
    match (sync, &outcome.error) {
        (None, None) => {}
        (Some(sync), Some(StorageError::Io(error))) if error.op() == sync.op => {}
        (_, error) => {
            return Err(format!(
                "the workload stopped with {error:?}, not with the scheduled fault"
            ));
        }
    }
    vfs.crash(point.tear)
        .map_err(|err| format!("the crash failed: {err}"))?;
    recover(&vfs, point.workload, &outcome)
}

fn open(vfs: &Arc<FaultVfs>) -> Result<Storage, String> {
    Storage::open(vfs.clone(), Path::new(DIR), options())
        .map_err(|err| format!("the reopen failed: {}", Chain::new(&err)))
}

/// Reopens the crashed database and checks that it holds a prefix of the
/// commit order, with every commit promised durable, then that it takes a
/// commit and keeps it.
fn recover(vfs: &Arc<FaultVfs>, workload: &Workload, outcome: &Outcome) -> Result<(), String> {
    let storage = open(vfs)?;
    let recovered = storage.snapshot().sequence().get();
    if !(outcome.durable..=outcome.attempted).contains(&recovered) {
        return Err(format!(
            "recovered through sequence {recovered}, outside {}..={}",
            outcome.durable, outcome.attempted
        ));
    }
    let state = workload
        .states
        .get(&recovered)
        .ok_or_else(|| format!("recovered through sequence {recovered}, which ends no commit"))?;
    let view = storage.writer_view().sequence().get();
    if view != recovered {
        return Err(format!(
            "the writer view is at {view}, the snapshot at {recovered}"
        ));
    }
    compare(&storage, state, &workload.keys)?;

    let next = (b"after".to_vec(), Some(b"the crash".to_vec()));
    let last = storage
        .write(batch(std::slice::from_ref(&next)), SyncPolicy::Always)
        .map_err(|err| format!("the commit after recovery failed: {}", Chain::new(&err)))?
        .get();
    if last != recovered + 1 {
        return Err(format!(
            "the commit after recovery took sequence {last}, not {}",
            recovered + 1
        ));
    }
    storage
        .close()
        .map_err(|err| format!("closing after recovery failed: {}", Chain::new(&err)))?;
    let mut after = state.clone();
    after.insert(next.0, next.1.expect("the commit puts a value"));
    let storage = open(vfs)?;
    compare(&storage, &after, &workload.keys)
        .map_err(|err| format!("after a commit and a reopen: {err}"))?;
    storage
        .close()
        .map_err(|err| format!("the last close failed: {}", Chain::new(&err)))
}

/// Checks that `storage` reads as `state`: walked forward and in reverse,
/// and with a point read of each of `keys`.
fn compare(storage: &Storage, state: &State, keys: &[Vec<u8>]) -> Result<(), String> {
    let at = storage.snapshot();
    let expected: Vec<(Vec<u8>, Vec<u8>)> = state
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for direction in [Direction::Forward, Direction::Reverse] {
        let mut found: Vec<(Vec<u8>, Vec<u8>)> = storage
            .iter(KeyRange::all(), &at, direction)
            .and_then(Iterator::collect)
            .map_err(|err| format!("a {direction:?} scan failed: {}", Chain::new(&err)))?;
        if direction == Direction::Reverse {
            found.reverse();
        }
        if found != expected {
            return Err(format!(
                "a {direction:?} scan read {} keys, expected {}: {}",
                found.len(),
                expected.len(),
                diff(&found, &expected)
            ));
        }
    }
    for key in keys {
        let found = storage
            .get(key, &at)
            .map_err(|err| format!("get failed: {}", Chain::new(&err)))?;
        if found.as_ref() != state.get(key) {
            return Err(format!(
                "get `{}` read {found:?}, expected {:?}",
                key.escape_ascii(),
                state.get(key)
            ));
        }
    }
    Ok(())
}

/// The first entry where two scans differ, for a failure report.
fn diff(found: &[(Vec<u8>, Vec<u8>)], expected: &[(Vec<u8>, Vec<u8>)]) -> String {
    let at = found
        .iter()
        .zip(expected)
        .position(|(a, b)| a != b)
        .unwrap_or(found.len().min(expected.len()));
    let entry = |entries: &[(Vec<u8>, Vec<u8>)]| {
        entries
            .get(at)
            .map(|(key, value)| format!("`{}` ({} bytes)", key.escape_ascii(), value.len()))
    };
    format!(
        "entry {at}: found {:?}, expected {:?}",
        entry(found),
        entry(expected)
    )
}

#[test]
fn crash_points() {
    let seed = testing::seed();
    let mut seeds = Pcg32::new(seed, 0);
    let sample_seed = seeds.next_u64();
    let workloads: Vec<(Workload, Vec<SyncPoint>)> = POLICIES
        .into_iter()
        .map(|policies| {
            let workload = workload(seeds.next_u64(), policies);
            let points = sync_points(&workload);
            (workload, points)
        })
        .collect();

    let mut all = Vec::new();
    for (workload, points) in &workloads {
        for profile in PROFILES {
            for tear in TEARS {
                let indices = (0..points.len()).map(Some).chain([None]);
                all.extend(indices.map(|index| CrashPoint {
                    workload,
                    index,
                    points,
                    profile,
                    tear,
                }));
            }
        }
    }
    let total = all.len();
    let chosen = choose(all, sample_seed);

    let failures: Vec<String> = chosen
        .iter()
        .filter_map(|point| crash_at(point).err().map(|err| format!("{point}: {err}")))
        .collect();
    assert!(
        failures.is_empty(),
        "{} of {} crash points failed, out of {total} (SOFTSHELL_SEED={seed:#x}):\n{}",
        failures.len(),
        chosen.len(),
        failures.join("\n")
    );
}
