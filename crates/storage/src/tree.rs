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
//! and the manifest that records each change.
//!
//! A flush writes the oldest immutable memtable to a level-0 SST file,
//! appends a version edit that adds the file and moves `log_number` past
//! the memtable's WAL segments, syncs the manifest, and only then installs
//! the new version and deletes those segments. So after any crash, every
//! commit is in an SST file the manifest lists, or in a WAL segment at or
//! past `log_number`.
//!
//! It also holds the memtable publish: a copy of the active memtable as of
//! the last append, which readers take instead of the commit queue's lock.
//! A snapshot pins the published memtable, the immutable ones, and the
//! current version together, under `state`'s lock, so it sees every
//! version exactly once: a switch moves the active memtable to the
//! immutable ones, and a flush moves the oldest immutable one into the
//! version, each under that lock.
//!
//! Lock order: `manifest`, then `state`, then `published`. The commit
//! queue's lock comes before `state` too. `manifest` is the flush lock:
//! only a flush or a rotation takes it, and it is held across their file
//! writes, so no commit and no reader ever waits for it.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_core::log;
use softshell_platform::vfs::Vfs;

use crate::commit::{lock, lock_even_if_poisoned, wait};
use crate::error::StorageError;
use crate::manifest::{ManifestWriter, VersionEdit, edit_error, write_current};
use crate::memtable::MemTable;
use crate::sst::{TableOptions, TableWriter};
use crate::version::{FileMeta, Level, Version, VersionSet};
use crate::wal::segment_name;

/// The version set, the flush queue, the manifest, and the memtable
/// publish, shared by the commit path, the flush thread, readers, and
/// [`Storage::flush`](crate::db::Storage::flush).
pub(crate) struct Tree {
    vfs: Arc<dyn Vfs>,
    dir: PathBuf,
    database: Id,
    limits: Limits,
    /// The manifest size past which a flush starts a new manifest.
    rotate_bytes: u64,
    state: Mutex<State>,
    /// Signaled when a memtable is queued, or the flush thread must stop.
    wake: Condvar,
    /// Signaled when a memtable is flushed, or the flush thread stops.
    flushed: Condvar,
    /// The live manifest. Its lock is the flush lock.
    manifest: Mutex<ManifestWriter>,
    /// The memtable publish: a copy of the active memtable as of the last
    /// append, or an empty one after a switch.
    published: Mutex<MemTable>,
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
    ) -> Self {
        Self {
            vfs,
            dir: dir.to_path_buf(),
            database,
            limits,
            rotate_bytes,
            state: Mutex::new(State {
                versions,
                immutables: VecDeque::new(),
                segments: BTreeSet::from([segment]),
                queued: 0,
                flushed: 0,
                stopping: false,
                flusher_gone: true,
                failure: None,
            }),
            wake: Condvar::new(),
            flushed: Condvar::new(),
            manifest: Mutex::new(manifest),
            published: Mutex::new(MemTable::new()),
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

    pub(crate) const fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Publishes `memtable`, a copy of the active memtable, to readers.
    pub(crate) fn publish(&self, memtable: MemTable) {
        // A memtable is replaced whole, so even a lock that a panic
        // poisoned holds a whole one.
        *lock_even_if_poisoned(&self.published) = memtable;
    }

    /// What a read at a snapshot needs: every memtable, newest first (the
    /// published one, then the immutable ones from the newest switch
    /// back), and the current version.
    ///
    /// Reads go on after writes halt, so this takes a lock that a panic
    /// poisoned too. The worst a panic between two changes under these
    /// locks can leave is a memtable both queued and published, or both
    /// queued and flushed into the version, so a read finds some versions
    /// twice, which never changes its result.
    pub(crate) fn pin(&self) -> (Vec<MemTable>, Arc<Version>) {
        let state = lock_even_if_poisoned(&self.state);
        let version = Arc::clone(state.versions.current());
        let active = lock_even_if_poisoned(&self.published).clone();
        let queued = state
            .immutables
            .iter()
            .rev()
            .map(|immutable| immutable.memtable.clone());
        (std::iter::once(active).chain(queued).collect(), version)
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

    /// Tells the flush thread to return once it finishes the flush it is
    /// running, if any.
    pub(crate) fn stop(&self) {
        crate::commit::lock_even_if_poisoned(&self.state).stopping = true;
        self.wake.notify_all();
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
        let (memtable, log_number, number) = {
            let mut state = lock(&self.state)?;
            let Some(front) = state.immutables.front() else {
                return Ok(false);
            };
            let job = (front.memtable.clone(), front.log_number);
            (job.0, job.1, state.versions.take_file_number())
        };
        let file = write_table(&*self.vfs, &self.dir, number, &memtable, &self.limits)?;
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
            state
                .versions
                .clone()
                .apply(&edit)
                .map_err(|err| edit_error(manifest.path(), manifest.size(), err))?;
        }
        manifest.append(&edit)?;
        let obsolete = {
            let mut state = lock(&self.state)?;
            // Only file numbers were taken since the check, which can't
            // make the edit fail.
            state
                .versions
                .apply(&edit)
                .map_err(|err| edit_error(manifest.path(), manifest.size(), err))?;
            state.immutables.pop_front();
            state.flushed = state.flushed.saturating_add(1);
            let obsolete: Vec<u64> = state.segments.range(..log_number).copied().collect();
            for number in &obsolete {
                state.segments.remove(number);
            }
            obsolete
        };
        self.flushed.notify_all();
        for number in obsolete {
            self.remove_obsolete(&self.dir.join(segment_name(number)));
        }
        if manifest.size() > self.rotate_bytes {
            self.rotate(&mut manifest)?;
        }
        Ok(true)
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

    /// The current version set, for tests.
    #[cfg(test)]
    pub(crate) fn versions(&self) -> VersionSet {
        crate::commit::lock_even_if_poisoned(&self.state)
            .versions
            .clone()
    }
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
