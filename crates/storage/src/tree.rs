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

//! The tree of sorted files as the engine changes it: the version set, the
//! immutable memtables waiting for the flush thread, the live WAL segments,
//! the manifest that records each change, and the files compactions hold.
//!
//! A flush writes the oldest immutable memtable to a level-0 SST file,
//! appends a version edit that adds the file and moves `log_number` past
//! the memtable's WAL segments, syncs the manifest, and only then installs
//! the new version and deletes those segments. So after any crash, every
//! commit is in an SST file the manifest lists, or in a WAL segment at or
//! past `log_number`.
//!
//! A compaction reserves its files, so no other compaction takes them,
//! writes its new files with no lock held, then appends one version edit
//! that adds them and deletes its inputs, and installs it. An input file
//! is deleted from disk only once no live [`Version`] lists it: the tree
//! keeps a weak reference to each one, and deletes the file after a flush,
//! a compaction, or a close finds that every version holding it is gone.
//! It drops the file's reader from the table cache first, so the cache
//! doesn't hold the file open.
//!
//! It also holds the memtable publish: a copy of the active memtable as of
//! the last append, which readers take instead of the commit queue's lock.
//! A snapshot pins the published memtable, the immutable ones, and the
//! current version together, under `state`'s lock, so it sees every
//! version exactly once: a switch moves the active memtable to the
//! immutable ones, and a flush moves the oldest immutable one into the
//! version, each under that lock. It reads its sequence number and enters
//! it in the snapshot list under that lock too, where a compaction reads
//! the list and the visible sequence number, so no compaction drops a
//! version a snapshot it missed can see.
//!
//! It also holds the waits of backpressure: a commit that the
//! crate-private `backpressure` module holds back waits on `compacted` for
//! level 0 to shrink, or on `flushed` for the flush queue to, under
//! `state`'s lock.
//!
//! Lock order: `manifest`, then `state`, then `published`, the commit
//! progress, or the snapshot list. The commit queue's lock comes before
//! `state` too. `manifest` is the install lock: a flush holds it across
//! its file writes, and a compaction across its edit, so no commit and no
//! reader ever waits for it. The caches' locks come after every other:
//! nothing else is locked while one is held.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_core::log;
use softshell_platform::vfs::Vfs;

use crate::cache::Caches;
use crate::commit::{lock, lock_even_if_poisoned, wait};
use crate::compaction::{self, Filter, Horizon, RangePick, Settings, Work};
use crate::db::{LevelStats, StorageStats};
use crate::error::StorageError;
use crate::iter::{KeyRange, Tables};
use crate::key::Sequence;
use crate::manifest::{
    ManifestWriter, VersionEdit, edit_error, manifest_name, read_current, read_identity,
    read_manifest_bytes, write_current,
};
use crate::memtable::MemTable;
use crate::sst::{TableOptions, TableWriter, table_name};
use crate::version::{FileMeta, LEVELS, Level, Version, VersionSet};
use crate::wal::segment_name;

/// The version set, the flush queue, the manifest, and the memtable
/// publish, shared by the commit path, the flush thread, readers, and
/// [`Storage::flush`](crate::db::Storage::flush).
pub(crate) struct Tree {
    vfs: Arc<dyn Vfs>,
    dir: PathBuf,
    database: Id,
    limits: Limits,
    /// The manifest size past which an install starts a new manifest.
    rotate_bytes: u64,
    /// When to compact, and how large a compaction's files grow.
    settings: Settings,
    /// The block cache and the table cache, which every read and
    /// compaction opens SST files through.
    caches: Caches,
    state: Mutex<State>,
    /// Signaled when a memtable is queued, or the flush thread must stop.
    wake: Condvar,
    /// Signaled when a memtable is flushed, the flush thread stops, or
    /// writes halt.
    flushed: Condvar,
    /// Signaled when a compaction may have become due, or the compaction
    /// threads must stop: after an install, a filter added, or a halt.
    work: Condvar,
    /// Signaled when a compaction ends and releases its files, or writes
    /// halt, so a caller waiting for busy files tries again.
    compacted: Condvar,
    /// The live manifest. Its lock is the install lock.
    manifest: Mutex<Manifest>,
    /// The memtable publish: a copy of the active memtable as of the last
    /// append, or an empty one after a switch.
    published: Mutex<MemTable>,
    /// The sequence number of every live snapshot, with how many are at
    /// each.
    snapshots: Arc<Mutex<BTreeMap<Sequence, usize>>>,
}

/// The live manifest, and whether a write to it failed.
struct Manifest {
    writer: ManifestWriter,
    /// A write, a sync, or a rotation failed, so how much of the manifest,
    /// or which one `CURRENT` names, is unknown: no edit is appended again
    /// until the database reopens (ADR-0011).
    failed: bool,
}

/// What the tree's mutex guards.
struct State {
    versions: VersionSet,
    /// The memtables switched out, oldest first, each waiting for its
    /// flush.
    immutables: VecDeque<Immutable>,
    /// The WAL segments on disk that may hold commits not yet in an SST
    /// file: the active one, and one for each immutable memtable.
    segments: BTreeSet<u64>,
    /// How many memtables have been queued, and how many flushed, since
    /// open.
    queued: u64,
    flushed: u64,
    /// The flush thread must return.
    stopping: bool,
    /// The flush thread has returned, or never started: no memtable
    /// queued now will be flushed until the database reopens.
    flusher_gone: bool,
    /// The error that stopped the flush thread, until
    /// [`Tree::wait_flushed`] hands it to a caller.
    failure: Option<StorageError>,
    /// The live files that compactions hold.
    busy: BTreeSet<u64>,
    /// Each level's round-robin cursor: the last user key of the file it
    /// compacted last.
    cursors: [Option<Vec<u8>>; LEVELS],
    /// Files that no version installed since lists, to delete once no
    /// version at all does.
    obsolete: Vec<(u64, Weak<FileMeta>)>,
    /// The compaction filters, by prefix, with the sequence number of each
    /// drop.
    filters: BTreeMap<Vec<u8>, Sequence>,
    /// What flushes and compactions have done since open.
    work_done: WorkDone,
}

/// What flushes and compactions have done since open, for
/// [`Storage::stats`](crate::db::Storage::stats).
#[derive(Clone, Copy, Debug, Default)]
struct WorkDone {
    /// Each level's compactions and bytes read and written. Its `files` and
    /// `bytes` stay 0: they come from the current version.
    levels: [LevelStats; LEVELS],
    flushes: u64,
    flush_time: Duration,
    compactions: u64,
    compaction_time: Duration,
}

impl WorkDone {
    /// The counters of `level`.
    fn level(&mut self, level: Level) -> Option<&mut LevelStats> {
        self.levels.get_mut(usize::from(level.get()))
    }

    /// Counts a flush that wrote `bytes` to level 0 and took `took`.
    fn flushed(&mut self, bytes: u64, took: Duration) {
        self.flushes = self.flushes.saturating_add(1);
        self.flush_time = self.flush_time.saturating_add(took);
        if let Some(level) = self.level(Level::ZERO) {
            level.bytes_written = level.bytes_written.saturating_add(bytes);
        }
    }

    /// Counts the compaction `work`, which wrote `bytes` and took `took`.
    /// A compaction that writes reads every file it holds, and one that
    /// writes nothing deletes them unread.
    fn compacted(&mut self, work: &Work, bytes: u64, took: Duration) {
        self.compactions = self.compactions.saturating_add(1);
        self.compaction_time = self.compaction_time.saturating_add(took);
        let Some(output) = work.output() else {
            return;
        };
        for (at, file) in work.files() {
            if let Some(level) = self.level(at) {
                level.bytes_read = level.bytes_read.saturating_add(file.size);
            }
        }
        if let Some(level) = self.level(output) {
            level.compactions = level.compactions.saturating_add(1);
            level.bytes_written = level.bytes_written.saturating_add(bytes);
        }
    }
}

/// What [`Storage::check`](crate::db::Storage::check) reads of the tree
/// under the install lock, so the version, the live WAL segments, and the
/// files that name the manifest agree with one another. Holding the
/// version keeps every file it lists on disk until the check drops it.
pub(crate) struct CheckView {
    /// The database's ID.
    pub(crate) database: Id,
    /// The version set the engine reads, with the current version.
    pub(crate) versions: VersionSet,
    /// The WAL segments that may hold commits not yet in an SST file.
    pub(crate) segments: BTreeSet<u64>,
    /// The ID that `IDENTITY` holds.
    pub(crate) identity: Result<Id, StorageError>,
    /// The path of the manifest that `CURRENT` names, or of the live one
    /// when `CURRENT` doesn't read.
    pub(crate) manifest: PathBuf,
    /// Whether `CURRENT` reads.
    pub(crate) current: Result<(), StorageError>,
    /// The manifest's whole contents.
    pub(crate) manifest_bytes: Result<Vec<u8>, StorageError>,
    /// Whether a write to the live manifest failed, so its last edit may
    /// be torn, and the engine's version may lack it.
    pub(crate) manifest_failed: bool,
}

/// Whether [`Tree::next_job`] waits for a compaction to become due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wait {
    /// Wait until one is due, or the compaction threads must stop.
    UntilDue,
    /// Return `None` when none is due now.
    No,
}

/// What a compaction needs from the commit progress.
#[derive(Clone, Copy, Debug)]
pub(crate) struct View {
    /// The visible sequence number.
    pub(crate) visible: Sequence,
    /// Whether writes are halted.
    pub(crate) halted: bool,
}

/// A compaction that holds its files: what it does, the version it was
/// picked from, and what readers could see when it was picked. Dropping it
/// releases its files.
pub(crate) struct Job<'a> {
    tree: &'a Tree,
    work: Work,
    version: Arc<Version>,
    horizon: Horizon,
}

impl Drop for Job<'_> {
    fn drop(&mut self) {
        let mut state = lock_even_if_poisoned(&self.tree.state);
        for (_, file) in self.work.files() {
            state.busy.remove(&file.number);
        }
        drop(state);
        self.tree.compacted.notify_all();
        self.tree.work.notify_all();
    }
}

impl fmt::Debug for Job<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Job")
            .field("work", &self.work)
            .field("horizon", &self.horizon)
            .finish_non_exhaustive()
    }
}

/// What a snapshot pins: its sequence number, every memtable, newest
/// first, the current version, and its entry in the snapshot list.
pub(crate) struct Pinned {
    pub(crate) sequence: Sequence,
    pub(crate) memtables: Vec<MemTable>,
    pub(crate) version: Arc<Version>,
    pub(crate) registration: Arc<Registration>,
}

/// A snapshot's entry in the snapshot list, removed when the last clone
/// of the snapshot is dropped.
pub(crate) struct Registration {
    list: Arc<Mutex<BTreeMap<Sequence, usize>>>,
    sequence: Sequence,
}

impl Drop for Registration {
    fn drop(&mut self) {
        // The list holds counts only, so one a panic poisoned is whole.
        let mut list = lock_even_if_poisoned(&self.list);
        if let Some(count) = list.get_mut(&self.sequence) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                list.remove(&self.sequence);
            }
        }
    }
}

/// A memtable switched out of the commit path.
struct Immutable {
    memtable: MemTable,
    /// The WAL segment that the commits after this memtable's start: once
    /// the memtable is flushed, the segments below it are no longer
    /// needed.
    log_number: u64,
}

impl Tree {
    /// The tree of a database just opened: `versions`, recorded in
    /// `manifest`, with `segment` the only live WAL segment. The flush
    /// thread isn't running yet.
    #[expect(
        clippy::too_many_arguments,
        reason = "every argument is part of the open database's state, built by recovery"
    )]
    pub(crate) fn new(
        vfs: Arc<dyn Vfs>,
        dir: &Path,
        database: Id,
        limits: Limits,
        versions: VersionSet,
        manifest: ManifestWriter,
        segment: u64,
        rotate_bytes: u64,
        settings: Settings,
        caches: Caches,
    ) -> Self {
        Self {
            vfs,
            dir: dir.to_path_buf(),
            database,
            limits,
            rotate_bytes,
            settings,
            caches,
            state: Mutex::new(State {
                versions,
                immutables: VecDeque::new(),
                segments: BTreeSet::from([segment]),
                queued: 0,
                flushed: 0,
                stopping: false,
                flusher_gone: true,
                failure: None,
                busy: BTreeSet::new(),
                cursors: Default::default(),
                obsolete: Vec::new(),
                filters: BTreeMap::new(),
                work_done: WorkDone::default(),
            }),
            wake: Condvar::new(),
            flushed: Condvar::new(),
            work: Condvar::new(),
            compacted: Condvar::new(),
            manifest: Mutex::new(Manifest {
                writer: manifest,
                failed: false,
            }),
            published: Mutex::new(MemTable::new()),
            snapshots: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    pub(crate) fn vfs(&self) -> &dyn Vfs {
        &*self.vfs
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) const fn database(&self) -> Id {
        self.database
    }

    /// Where reads and compactions find the SST files, through the
    /// caches.
    pub(crate) fn tables(&self) -> Tables<'_> {
        Tables {
            vfs: &*self.vfs,
            dir: &self.dir,
            limits: &self.limits,
            caches: &self.caches,
        }
    }

    /// Publishes `memtable`, a copy of the active memtable, to readers.
    pub(crate) fn publish(&self, memtable: MemTable) {
        // A memtable is replaced whole, so even a lock that a panic
        // poisoned holds a whole one.
        *lock_even_if_poisoned(&self.published) = memtable;
    }

    /// What a read at a snapshot needs: the sequence number `sequence`
    /// gives, entered in the snapshot list; every memtable, newest first
    /// (the published one, then the immutable ones from the newest switch
    /// back); and the current version.
    ///
    /// A commit is in the published memtable before its sequence number is
    /// appended or visible, so whatever moved it since is pinned too.
    ///
    /// Reads go on after writes halt, so this takes a lock that a panic
    /// poisoned too. The worst a panic between two changes under these
    /// locks can leave is a memtable both queued and published, or both
    /// queued and flushed into the version, so a read finds some versions
    /// twice, which never changes its result.
    pub(crate) fn pin(&self, sequence: impl FnOnce() -> Sequence) -> Pinned {
        let state = lock_even_if_poisoned(&self.state);
        let sequence = sequence();
        let registration = self.register(sequence);
        let version = Arc::clone(state.versions.current());
        let active = lock_even_if_poisoned(&self.published).clone();
        let queued = state
            .immutables
            .iter()
            .rev()
            .map(|immutable| immutable.memtable.clone());
        Pinned {
            sequence,
            memtables: std::iter::once(active).chain(queued).collect(),
            version,
            registration,
        }
    }

    /// Enters a snapshot at `sequence` in the snapshot list.
    fn register(&self, sequence: Sequence) -> Arc<Registration> {
        let mut list = lock_even_if_poisoned(&self.snapshots);
        let count = list.entry(sequence).or_insert(0);
        *count = count.saturating_add(1);
        Arc::new(Registration {
            list: Arc::clone(&self.snapshots),
            sequence,
        })
    }

    /// Takes the next file number.
    pub(crate) fn take_file_number(&self) -> Result<u64, StorageError> {
        Ok(lock(&self.state)?.versions.take_file_number())
    }

    /// Queues `memtable` for the flush thread, and publishes an empty
    /// active memtable in its place. `segment`, the new active WAL
    /// segment, holds every commit after it.
    pub(crate) fn queue(&self, memtable: MemTable, segment: u64) -> Result<(), StorageError> {
        let mut state = lock(&self.state)?;
        state.segments.insert(segment);
        state.immutables.push_back(Immutable {
            memtable,
            log_number: segment,
        });
        state.queued = state.queued.saturating_add(1);
        // Under `state`'s lock, so no snapshot pins the memtable twice, or
        // misses it.
        self.publish(MemTable::new());
        drop(state);
        self.wake.notify_all();
        Ok(())
    }

    /// Marks the flush thread as running.
    pub(crate) fn flusher_started(&self) -> Result<(), StorageError> {
        lock(&self.state)?.flusher_gone = false;
        Ok(())
    }

    /// Blocks the flush thread until a memtable waits for it, and returns
    /// `true`; or returns `false` once it must stop.
    pub(crate) fn wait_for_work(&self) -> Result<bool, StorageError> {
        let mut state = lock(&self.state)?;
        loop {
            if state.stopping {
                return Ok(false);
            }
            if !state.immutables.is_empty() {
                return Ok(true);
            }
            state = wait(&self.wake, state)?;
        }
    }

    /// Records that the flush thread has returned, with the error that
    /// stopped it, if any, and wakes every caller waiting for a flush.
    /// It runs as the thread returns, even when it panics.
    pub(crate) fn flusher_gone(&self, failure: Option<StorageError>) {
        let mut state = crate::commit::lock_even_if_poisoned(&self.state);
        state.flusher_gone = true;
        if state.failure.is_none() {
            state.failure = failure;
        }
        drop(state);
        self.flushed.notify_all();
    }

    /// Tells the flush thread and the compaction threads to return once
    /// each finishes the flush or compaction it is running, if any.
    pub(crate) fn stop(&self) {
        crate::commit::lock_even_if_poisoned(&self.state).stopping = true;
        self.wake.notify_all();
        self.wake_compactions();
    }

    /// Wakes the compaction threads, callers waiting for busy files, and
    /// commits that backpressure holds back, to look again: writes halted,
    /// or the threads must stop.
    pub(crate) fn wake_compactions(&self) {
        // Taking the lock between the change and the signal means no
        // waiter that checked before the change misses the signal.
        drop(lock_even_if_poisoned(&self.state));
        self.work.notify_all();
        self.compacted.notify_all();
        self.flushed.notify_all();
    }

    /// The number of files in level 0 of the current version.
    pub(crate) fn level0_files(&self) -> Result<usize, StorageError> {
        let state = lock(&self.state)?;
        Ok(level0_files(&state))
    }

    /// The number of memtables waiting for the flush thread.
    pub(crate) fn immutables(&self) -> Result<usize, StorageError> {
        Ok(lock(&self.state)?.immutables.len())
    }

    /// Waits until level 0 holds fewer than `stop` files, and returns how
    /// many it holds then. Compaction installs and halts wake it.
    ///
    /// # Errors
    ///
    /// [`StorageError::Halted`] when `view` says writes are halted, or a
    /// panic poisoned a lock, and [`StorageError::Stalled`] once `deadline`
    /// passes.
    pub(crate) fn wait_for_level0_below(
        &self,
        stop: usize,
        deadline: Option<Instant>,
        view: &dyn Fn() -> View,
    ) -> Result<usize, StorageError> {
        self.wait_until(&self.compacted, deadline, view, |state| {
            let files = level0_files(state);
            Ok((files < stop).then_some(files))
        })
    }

    /// Waits until fewer than `max` memtables wait for the flush thread,
    /// and returns how many wait then. Flushes and halts wake it.
    ///
    /// # Errors
    ///
    /// [`StorageError::Halted`] when `view` says writes are halted, the
    /// flush thread is gone, or a panic poisoned a lock, and
    /// [`StorageError::Stalled`] once `deadline` passes.
    pub(crate) fn wait_for_immutables_below(
        &self,
        max: usize,
        deadline: Option<Instant>,
        view: &dyn Fn() -> View,
    ) -> Result<usize, StorageError> {
        self.wait_until(&self.flushed, deadline, view, |state| {
            let queued = state.immutables.len();
            if queued < max {
                Ok(Some(queued))
            } else if state.flusher_gone {
                Err(StorageError::Halted)
            } else {
                Ok(None)
            }
        })
    }

    /// Waits on `signal`, under `state`'s lock, until `ready` returns a
    /// value or an error. Halted writes come first, so a commit never goes
    /// on after a halt it could see.
    fn wait_until<T>(
        &self,
        signal: &Condvar,
        deadline: Option<Instant>,
        view: &dyn Fn() -> View,
        mut ready: impl FnMut(&State) -> Result<Option<T>, StorageError>,
    ) -> Result<T, StorageError> {
        let mut state = lock(&self.state)?;
        loop {
            if view().halted {
                return Err(StorageError::Halted);
            }
            if let Some(value) = ready(&state)? {
                return Ok(value);
            }
            state = wait_before(signal, state, deadline)?;
        }
    }

    /// Waits until every memtable queued so far is flushed.
    ///
    /// # Errors
    ///
    /// The error that stopped the flush thread, to the first caller that
    /// waits after it, and [`StorageError::Halted`] to any other caller
    /// once the thread is gone with memtables left.
    pub(crate) fn wait_flushed(&self) -> Result<(), StorageError> {
        let mut state = lock(&self.state)?;
        let target = state.queued;
        loop {
            if state.flushed >= target {
                return Ok(());
            }
            if state.flusher_gone {
                return Err(state.failure.take().unwrap_or(StorageError::Halted));
            }
            state = wait(&self.flushed, state)?;
        }
    }

    /// Flushes the oldest immutable memtable, if there is one, and returns
    /// whether there was.
    ///
    /// Writes the SST file, appends the version edit to the manifest, then
    /// installs it and deletes the WAL segments it made obsolete. Starts a
    /// new manifest once the live one passes the rotation size.
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when writing or syncing the SST file, the
    /// manifest, or `CURRENT` fails, and the errors of
    /// [`write_table`]. The caller must halt writes after any of them.
    pub(crate) fn flush_front(&self) -> Result<bool, StorageError> {
        let mut manifest = lock(&self.manifest)?;
        if manifest.failed {
            return Err(StorageError::Halted);
        }
        let (memtable, log_number, number) = {
            let mut state = lock(&self.state)?;
            let Some(front) = state.immutables.front() else {
                return Ok(false);
            };
            let job = (front.memtable.clone(), front.log_number);
            (job.0, job.1, state.versions.take_file_number())
        };
        let started = Instant::now();
        let file = write_table(&*self.vfs, &self.dir, number, &memtable, &self.limits)?;
        let bytes = file.size;
        let mut edit = VersionEdit::new();
        edit.set_log_number(log_number);
        edit.set_last_sequence(memtable.last_sequence());
        edit.add_file(Level::ZERO, file);
        {
            let state = lock(&self.state)?;
            edit.set_next_file_number(state.versions.next_file_number());
            // Only a bug makes the version set refuse the edit; check it
            // before it is written, so the manifest never holds one that
            // replay would refuse.
            check_edit(&state.versions, &manifest.writer, &edit)?;
        }
        append_edit(&mut manifest, &edit)?;
        let obsolete = {
            let mut state = lock(&self.state)?;
            // Only file numbers were taken since the check, which can't
            // make the edit fail.
            apply_edit(&mut state.versions, &manifest.writer, &edit)?;
            state.work_done.flushed(bytes, started.elapsed());
            state.immutables.pop_front();
            let obsolete: Vec<u64> = state.segments.range(..log_number).copied().collect();
            for number in &obsolete {
                state.segments.remove(number);
            }
            obsolete
        };
        for number in obsolete {
            self.remove_obsolete(&self.dir.join(segment_name(number)));
        }
        // Counted only now, so `wait_flushed` returns once the segments the
        // flush made obsolete are deleted too.
        {
            let mut state = lock(&self.state)?;
            state.flushed = state.flushed.saturating_add(1);
        }
        self.flushed.notify_all();
        self.work.notify_all();
        self.rotate_if_due(&mut manifest)?;
        drop(manifest);
        self.sweep();
        Ok(true)
    }

    /// Starts a new manifest once the live one passes the rotation size.
    /// A failure marks the manifest failed.
    fn rotate_if_due(&self, manifest: &mut Manifest) -> Result<(), StorageError> {
        if manifest.writer.size() <= self.rotate_bytes {
            return Ok(());
        }
        let rotated = self.rotate(&mut manifest.writer);
        manifest.failed |= rotated.is_err();
        rotated
    }

    /// Replaces `manifest` with a new one that starts with a snapshot of
    /// the current version, points `CURRENT` at it, and deletes the old
    /// one.
    fn rotate(&self, manifest: &mut ManifestWriter) -> Result<(), StorageError> {
        let (number, versions) = {
            let mut state = lock(&self.state)?;
            let number = state.versions.take_file_number();
            (number, state.versions.clone())
        };
        let next = ManifestWriter::create(&*self.vfs, &self.dir, number, self.database, &versions)?;
        write_current(&*self.vfs, &self.dir, number)?;
        let old = std::mem::replace(manifest, next);
        log::info!(
            "manifest {} passed {} bytes; the database now uses {}",
            old.path().display(),
            self.rotate_bytes,
            manifest.path().display()
        );
        self.remove_obsolete(old.path());
        Ok(())
    }

    /// Deletes a file that no version needs. A failure is only logged: the
    /// next open deletes the file.
    fn remove_obsolete(&self, path: &Path) {
        if let Err(err) = self.vfs.remove(path) {
            log::warn!(
                "couldn't delete {}, which the database no longer needs; the next open deletes it: {}",
                path.display(),
                softshell_core::error::Chain::new(&err)
            );
        }
    }

    /// Deletes every file that no version installed since lists, once no
    /// live version lists it either: every snapshot and read that pinned
    /// such a version is gone. Each file's reader leaves the table cache
    /// first, so the cache doesn't hold the file open.
    pub(crate) fn sweep(&self) {
        let dead: Vec<u64> = {
            let mut state = lock_even_if_poisoned(&self.state);
            let mut dead = Vec::new();
            state.obsolete.retain(|(number, file)| {
                let gone = file.strong_count() == 0;
                if gone {
                    dead.push(*number);
                }
                !gone
            });
            dead
        };
        for number in dead {
            self.caches.forget_table(number);
            let path = self.dir.join(table_name(number));
            self.remove_obsolete(&path);
            log::debug!("deleted {}: no version lists it", path.display());
        }
        // Every install sweeps after it: a flush, a compaction, and the
        // inline work after a commit.
        #[cfg(feature = "dev")]
        self.check_installed();
    }

    /// Adds a compaction filter, or replaces the one for `prefix`, and
    /// wakes the compaction threads, which may now delete files.
    pub(crate) fn add_filter(&self, prefix: &[u8], dropped_at: Sequence) {
        lock_even_if_poisoned(&self.state)
            .filters
            .insert(prefix.to_vec(), dropped_at);
        self.work.notify_all();
    }

    /// Removes the compaction filter for `prefix`, and returns whether
    /// there was one.
    pub(crate) fn remove_filter(&self, prefix: &[u8]) -> bool {
        lock_even_if_poisoned(&self.state)
            .filters
            .remove(prefix)
            .is_some()
    }

    /// What readers may see now: the live snapshots and the visible
    /// sequence number, which `state`'s lock keeps from changing under a
    /// snapshot being taken, and the filters.
    fn horizon(&self, state: &State, visible: Sequence) -> Horizon {
        let snapshots: Vec<Sequence> = lock_even_if_poisoned(&self.snapshots)
            .keys()
            .copied()
            .collect();
        let filters = state
            .filters
            .iter()
            .map(|(prefix, &dropped_at)| Filter {
                prefix: prefix.clone(),
                dropped_at,
            })
            .collect();
        Horizon::new(visible, snapshots, filters)
    }

    /// Reserves `work`'s files and returns it as a job.
    fn reserve(&self, state: &mut State, work: Work, horizon: Horizon) -> Job<'_> {
        for (_, file) in work.files() {
            state.busy.insert(file.number);
        }
        Job {
            tree: self,
            work,
            version: Arc::clone(state.versions.current()),
            horizon,
        }
    }

    /// The next compaction that is due, with its files reserved, as
    /// "Compaction" in the storage spec picks it; or, when none is due,
    /// `None` at once with [`Wait::No`], or after waiting until one is with
    /// [`Wait::UntilDue`]. `None` too once the compaction threads must stop
    /// or `view` says writes are halted.
    ///
    /// # Errors
    ///
    /// [`StorageError::Halted`] when a panic poisoned a lock.
    pub(crate) fn next_job(
        &self,
        view: &dyn Fn() -> View,
        until: Wait,
    ) -> Result<Option<Job<'_>>, StorageError> {
        let mut state = lock(&self.state)?;
        loop {
            let view = view();
            if state.stopping || view.halted {
                return Ok(None);
            }
            let horizon = self.horizon(&state, view.visible);
            let version = Arc::clone(state.versions.current());
            let state_now = &mut *state;
            let chosen = compaction::choose(
                &version,
                &state_now.busy,
                &mut state_now.cursors,
                &self.settings,
                &horizon,
            );
            if let Some(work) = chosen {
                return Ok(Some(self.reserve(&mut state, work, horizon)));
            }
            match until {
                Wait::No => return Ok(None),
                Wait::UntilDue => state = wait(&self.work, state)?,
            }
        }
    }

    /// The deepest level with a file that may hold a key of `range`, if
    /// any.
    pub(crate) fn deepest_holding(&self, range: &KeyRange) -> Result<Option<Level>, StorageError> {
        let state = lock(&self.state)?;
        let current = state.versions.current();
        Ok((0..=Level::MAX.get())
            .rev()
            .filter_map(Level::new)
            .find(|&level| current.files(level).iter().any(|file| range.overlaps(file))))
    }

    /// A compaction of every file of `level` that may hold a key of
    /// `range` into the level below, with its files reserved, or `None`
    /// when no file of `level` overlaps it. It waits while another
    /// compaction holds a file it needs.
    ///
    /// # Errors
    ///
    /// [`StorageError::Halted`] when `view` says writes are halted, or a
    /// panic poisoned a lock.
    pub(crate) fn reserve_range(
        &self,
        level: Level,
        range: &KeyRange,
        view: &dyn Fn() -> View,
    ) -> Result<Option<Job<'_>>, StorageError> {
        let mut state = lock(&self.state)?;
        loop {
            let view = view();
            if view.halted {
                return Err(StorageError::Halted);
            }
            let version = Arc::clone(state.versions.current());
            match compaction::pick_range(&version, &state.busy, level, range) {
                RangePick::Nothing => return Ok(None),
                RangePick::Work(work) => {
                    let horizon = self.horizon(&state, view.visible);
                    return Ok(Some(self.reserve(&mut state, work, horizon)));
                }
                RangePick::Busy => state = wait(&self.compacted, state)?,
            }
        }
    }

    /// A rewrite of one file of `level` that may hold a key of `range`
    /// and isn't in `skip`, with the file reserved, or `None` when no such
    /// file is left. It waits while another compaction holds every such
    /// file.
    ///
    /// # Errors
    ///
    /// [`StorageError::Halted`] when `view` says writes are halted, or a
    /// panic poisoned a lock.
    pub(crate) fn reserve_rewrite(
        &self,
        level: Level,
        range: &KeyRange,
        skip: &BTreeSet<u64>,
        view: &dyn Fn() -> View,
    ) -> Result<Option<Job<'_>>, StorageError> {
        let mut state = lock(&self.state)?;
        loop {
            let view = view();
            if view.halted {
                return Err(StorageError::Halted);
            }
            let version = Arc::clone(state.versions.current());
            match compaction::pick_rewrite(&version, &state.busy, level, range, skip) {
                RangePick::Nothing => return Ok(None),
                RangePick::Work(work) => {
                    let horizon = self.horizon(&state, view.visible);
                    return Ok(Some(self.reserve(&mut state, work, horizon)));
                }
                RangePick::Busy => state = wait(&self.compacted, state)?,
            }
        }
    }

    /// Runs `job`: writes its new files, then installs them with one
    /// version edit that deletes its inputs, unless `halted` says writes
    /// halted meanwhile. Then deletes the files no live version lists.
    /// Returns the new files' numbers.
    ///
    /// # Errors
    ///
    /// Those of [`compaction::merge`] and of the install: [`StorageError::Io`]
    /// when writing or syncing the manifest or `CURRENT` fails, and
    /// [`StorageError::Halted`] when writes halted, or the manifest failed
    /// earlier. The caller must halt writes after any of them.
    pub(crate) fn run_job(
        &self,
        job: Job<'_>,
        halted: impl Fn() -> bool,
    ) -> Result<Vec<u64>, StorageError> {
        let started = Instant::now();
        let outputs = match job.work.output() {
            None => Vec::new(),
            Some(output) => {
                let files: Vec<&Arc<FileMeta>> =
                    job.work.files().into_iter().map(|(_, file)| file).collect();
                compaction::merge(
                    self.tables(),
                    output,
                    &files,
                    &job.version,
                    &job.horizon,
                    self.settings.target_file_bytes,
                    || self.take_file_number(),
                )?
            }
        };
        if halted() {
            return Err(StorageError::Halted);
        }
        let added = self.install(&job, outputs, started)?;
        drop(job);
        self.sweep();
        Ok(added)
    }

    /// Appends and installs the version edit of `job`, which wrote
    /// `outputs`: it deletes every file the job holds and adds `outputs`
    /// to the level the job writes. The deleted files go on the obsolete
    /// list. Returns the new files' numbers.
    fn install(
        &self,
        job: &Job<'_>,
        outputs: Vec<FileMeta>,
        started: Instant,
    ) -> Result<Vec<u64>, StorageError> {
        let mut manifest = lock(&self.manifest)?;
        if manifest.failed {
            return Err(StorageError::Halted);
        }
        let mut edit = VersionEdit::new();
        for (level, file) in job.work.files() {
            edit.delete_file(level, file.number);
        }
        let added: Vec<u64> = outputs.iter().map(|file| file.number).collect();
        let written = outputs
            .iter()
            .fold(0_u64, |sum, file| sum.saturating_add(file.size));
        if let Some(output) = job.work.output() {
            for file in outputs {
                edit.add_file(output, file);
            }
        }
        {
            let state = lock(&self.state)?;
            edit.set_next_file_number(state.versions.next_file_number());
            check_edit(&state.versions, &manifest.writer, &edit)?;
        }
        append_edit(&mut manifest, &edit)?;
        {
            let mut state = lock(&self.state)?;
            apply_edit(&mut state.versions, &manifest.writer, &edit)?;
            state
                .work_done
                .compacted(&job.work, written, started.elapsed());
            for (_, file) in job.work.files() {
                state.busy.remove(&file.number);
                state.obsolete.push((file.number, Arc::downgrade(file)));
            }
        }
        log::debug!(
            "compacted {} files into {} new ones: {:?}",
            job.work.files().len(),
            added.len(),
            job.work
        );
        self.rotate_if_due(&mut manifest)?;
        drop(manifest);
        self.work.notify_all();
        self.compacted.notify_all();
        Ok(added)
    }

    /// Adds to `stats` what the tree knows: each level's files and bytes
    /// now, what flushes and compactions have done, and what reads did
    /// through the block cache.
    pub(crate) fn add_stats(&self, stats: &mut StorageStats) {
        // Every counter is whole on its own, so a lock a panic poisoned
        // still holds counts worth reporting.
        let state = lock_even_if_poisoned(&self.state);
        let done = state.work_done;
        let current = Arc::clone(state.versions.current());
        drop(state);
        for (at, level) in (0..=Level::MAX.get())
            .filter_map(Level::new)
            .zip(&mut stats.levels)
        {
            let files = current.files(at);
            let counted = done
                .levels
                .get(usize::from(at.get()))
                .copied()
                .unwrap_or_default();
            *level = LevelStats {
                files: files.len(),
                bytes: files
                    .iter()
                    .fold(0_u64, |sum, file| sum.saturating_add(file.size)),
                ..counted
            };
        }
        stats.flushes = done.flushes;
        stats.flush_time = done.flush_time;
        stats.compactions = done.compactions;
        stats.compaction_time = done.compaction_time;
        let reads = self.caches.counts();
        stats.block_cache_hits = reads.hits;
        stats.block_cache_misses = reads.misses;
        stats.data_blocks_read = reads.blocks_read;
        stats.filter_probes = reads.filter_probes;
        stats.filter_false_positives = reads.filter_false_positives;
    }

    /// What [`Storage::check`](crate::db::Storage::check) checks, read under
    /// the install lock: no flush or compaction installs meanwhile, so the
    /// manifest on disk holds exactly the version the engine reads. Reading
    /// `CURRENT`, `IDENTITY`, and the manifest holds the lock that much
    /// longer; a flush or compaction ready to install waits for it.
    pub(crate) fn check_view(&self) -> CheckView {
        // A poisoned lock means a panic during an install, which halted
        // writes; the files are still worth checking.
        let manifest = lock_even_if_poisoned(&self.manifest);
        let (versions, segments) = {
            let state = lock_even_if_poisoned(&self.state);
            (state.versions.clone(), state.segments.clone())
        };
        let identity = read_identity(&*self.vfs, &self.dir);
        let current = read_current(&*self.vfs, &self.dir);
        let path = match &current {
            Ok(number) => self.dir.join(manifest_name(*number)),
            Err(_) => manifest.writer.path().to_path_buf(),
        };
        let manifest_bytes = read_manifest_bytes(&*self.vfs, &path);
        CheckView {
            database: self.database,
            versions,
            segments,
            identity,
            manifest: path,
            current: current.map(|_| ()),
            manifest_bytes,
            manifest_failed: manifest.failed,
        }
    }

    /// Whether WAL segment `number` may still hold commits not yet in an
    /// SST file, so it must be on disk.
    pub(crate) fn segment_is_live(&self, number: u64) -> bool {
        lock_even_if_poisoned(&self.state)
            .segments
            .contains(&number)
    }

    /// Under the `dev` feature, after every install: checks that the
    /// current version keeps the level invariants, 6 and 7 in the storage
    /// spec, and panics if it doesn't, because that is a bug in the engine.
    /// It reads only memory: the engine's tests count every file system
    /// operation, so a check that listed the directory would change them.
    #[cfg(feature = "dev")]
    fn check_installed(&self) {
        if std::thread::panicking() {
            return;
        }
        let state = lock_even_if_poisoned(&self.state);
        let problems =
            crate::check::level_problems(state.versions.current(), state.versions.last_sequence());
        drop(state);
        assert!(
            problems.is_empty(),
            "an install broke the level invariants: {problems:?}"
        );
    }

    /// The current version set, for tests.
    #[cfg(test)]
    pub(crate) fn versions(&self) -> VersionSet {
        crate::commit::lock_even_if_poisoned(&self.state)
            .versions
            .clone()
    }

    /// The files compactions hold, and the files waiting to be deleted,
    /// for tests.
    #[cfg(test)]
    pub(crate) fn compaction_state(&self) -> (BTreeSet<u64>, Vec<u64>) {
        let state = lock_even_if_poisoned(&self.state);
        let obsolete = state.obsolete.iter().map(|(number, _)| *number).collect();
        (state.busy.clone(), obsolete)
    }
}

/// The number of files in level 0 of `state`'s current version.
fn level0_files(state: &State) -> usize {
    state.versions.current().files(Level::ZERO).len()
}

/// Waits on `signal` with `guard`'s lock released, until it is signaled or
/// `deadline` passes.
///
/// # Errors
///
/// [`StorageError::Stalled`] when `deadline` has passed, and
/// [`StorageError::Halted`] when a panic poisoned the lock.
fn wait_before<'a, T>(
    signal: &Condvar,
    guard: MutexGuard<'a, T>,
    deadline: Option<Instant>,
) -> Result<MutexGuard<'a, T>, StorageError> {
    let Some(deadline) = deadline else {
        return wait(signal, guard);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(StorageError::Stalled);
    }
    signal
        .wait_timeout(guard, left)
        .map(|(guard, _)| guard)
        .map_err(|_| StorageError::Halted)
}

/// Checks `edit` against a copy of `versions`, so the manifest never holds
/// an edit that replay would refuse. Only a bug makes it fail.
fn check_edit(
    versions: &VersionSet,
    manifest: &ManifestWriter,
    edit: &VersionEdit,
) -> Result<(), StorageError> {
    versions
        .clone()
        .apply(edit)
        .map_err(|err| edit_error(manifest.path(), manifest.size(), err))
}

/// Applies `edit`, which [`check_edit`] passed, to `versions`.
fn apply_edit(
    versions: &mut VersionSet,
    manifest: &ManifestWriter,
    edit: &VersionEdit,
) -> Result<(), StorageError> {
    versions
        .apply(edit)
        .map_err(|err| edit_error(manifest.path(), manifest.size(), err))
}

/// Appends `edit` to the manifest and syncs it, and marks the manifest
/// failed if that fails.
fn append_edit(manifest: &mut Manifest, edit: &VersionEdit) -> Result<(), StorageError> {
    let appended = manifest.writer.append(edit);
    manifest.failed |= appended.is_err();
    appended
}

impl fmt::Debug for Tree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tree")
            .field("dir", &self.dir)
            .field("database", &self.database)
            .finish_non_exhaustive()
    }
}

/// Writes every version in `memtable` to SST file `number` in `dir`, under
/// `limits`, and returns what a version edit records about it.
///
/// # Errors
///
/// The errors of [`TableWriter::create`], [`TableWriter::add`], and
/// [`TableWriter::finish`]: [`StorageError::Io`], or
/// [`StorageError::Limit`] for an entry or a block too large for `limits`.
/// The file is then left in `tmp/`, which the next open empties.
pub(crate) fn write_table(
    vfs: &dyn Vfs,
    dir: &Path,
    number: u64,
    memtable: &MemTable,
    limits: &Limits,
) -> Result<FileMeta, StorageError> {
    let mut writer = TableWriter::create(vfs, dir, number, TableOptions::default(), limits)?;
    for entry in memtable.iter() {
        writer.add(entry.user_key(), entry.sequence(), entry.value())?;
    }
    let info = writer.finish()?;
    Ok(FileMeta::from_table(number, &info))
}
