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

//! [`FaultVfs`], a [`Vfs`] that simulates crashes and I/O errors, so tests
//! can check that the storage engine never loses an acknowledged commit.
//!
//! A test over the real filesystem can't cut the power between two
//! operations, and can't make the disk fail on cue. `FaultVfs` can: it
//! knows which bytes and names each sync made durable, so it can rewind the
//! files to what a power loss would leave, and it can make any chosen call
//! fail. ADR-0018 (a fault-injecting filesystem, process kills, and our own
//! fuzzer) says why the project builds this rather than relying on process
//! kills alone, and "`MemVfs` and `FaultVfs`" in
//! `docs/subsystems/platform.md` describes the design.
//!
//! This module is compiled for this crate's tests, and elsewhere only with
//! the `fault-injection` feature, which `cargo xtask crash`, the fuzz
//! targets, and other crates' tests turn on. No release build includes it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use crate::error::{VfsError, VfsErrorKind};
use crate::vfs::{FileLock, OpKind, RandomAccessFile, Vfs, WritableFile, parent_dir};

/// A [`Vfs`] that wraps another and simulates crashes and I/O errors.
///
/// Every operation goes to the wrapped `Vfs`, which holds the files as a
/// running process sees them. Beside it, `FaultVfs` keeps its own copy of
/// each file it has seen, how many of the file's bytes are synced, and
/// which names are durable, so it knows what a power loss would leave:
///
/// - [`crash`](FaultVfs::crash) rewrites the wrapped `Vfs` to that state.
///   Each file keeps its synced bytes, plus a torn prefix of the unsynced
///   ones if the [`Tear`] asks for one, and each name is where the
///   [`DirProfile`]'s rules leave it.
/// - [`fail_at`](FaultVfs::fail_at) makes a chosen call fail, such as the
///   third [`WritableFile::sync_data`].
/// - [`op_count`](FaultVfs::op_count) counts the operations so far, so a
///   test can fail or crash at each one in turn.
/// - [`hold_sync`](FaultVfs::hold_sync) holds a chosen
///   [`WritableFile::sync_data`] open until the test lets it go, so a test
///   can check what other threads see while a sync is in progress.
///
/// A crash also ends the simulated process. Every handle opened before it
/// fails from then on, and every lock taken before it is released, as the
/// OS releases the locks of a process that dies.
///
/// What `FaultVfs` assumes:
///
/// - A directory is durable as soon as it is created. The durability
///   contract in `docs/03-platforms.md` covers files, and a crash never
///   removes a directory.
/// - A file that was in the wrapped `Vfs` before `FaultVfs` first touched
///   it is durable, with the contents it had then. A file it can't read is
///   left untracked, and a crash leaves it alone.
/// - A path names a file by its components, so `./db/a` and `db/a` are one
///   file. It doesn't resolve `..` or links, which the engine never uses.
///
/// ```
/// use std::path::Path;
///
/// use softshell_platform::fault::{DirProfile, FaultVfs, Tear};
/// use softshell_platform::mem::MemVfs;
/// use softshell_platform::vfs::Vfs;
///
/// let vfs = FaultVfs::new(MemVfs::new(), DirProfile::Unix);
/// let dir = Path::new("db");
/// vfs.create_dir_all(dir)?;
/// let path = dir.join("000001.wal");
/// let mut wal = vfs.create_new(&path)?;
/// vfs.sync_dir(dir)?; // the file's name is durable
/// wal.append(b"commit 1;")?;
/// wal.sync_data()?; // and so is the first commit
/// wal.append(b"commit 2;")?; // but not the second
///
/// vfs.crash(Tear::DropAll)?;
/// let wal = vfs.open_read(&path)?;
/// let mut buf = vec![0; usize::try_from(wal.len())?];
/// wal.read_exact_at(0, &mut buf)?;
/// assert_eq!(buf, b"commit 1;");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct FaultVfs {
    inner: Box<dyn Vfs>,
    profile: DirProfile,
    /// Shared with the handles, which record their appends and syncs here.
    state: Arc<Mutex<State>>,
}

/// When a [`FaultVfs`] counts a change to a directory as durable: a file
/// created, renamed, or removed in it.
///
/// [`Vfs::rename_durable`] is durable when it returns under either
/// profile, because it syncs the directory itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DirProfile {
    /// A change is durable only once [`Vfs::sync_dir`] on its directory
    /// succeeds, as POSIX promises; until then a crash undoes it.
    Unix,
    /// A change is durable at once, as NTFS's metadata journal may make it.
    /// The engine never relies on this. Crash tests run both profiles to
    /// show it is correct either way.
    Ntfs,
}

/// What [`FaultVfs::crash`] leaves of the bytes appended to each file since
/// its last sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Tear {
    /// None of them: each file ends where its last sync left it.
    DropAll,
    /// A prefix of them, the way a power loss in the middle of a write
    /// leaves the sectors that reached the disk.
    ///
    /// Every unsynced write but the last is kept whole. The last one ends
    /// at the largest multiple of `align`, counted from the start of the
    /// file, that isn't past its end. If that multiple is before the write
    /// starts, the last write is dropped whole.
    KeepAlignedPrefix {
        /// The sector size, in bytes, at least 1. [`Tear::SECTOR`] is the
        /// usual one.
        align: u32,
    },
}

impl Tear {
    /// The sector size that crash tests tear writes at, unless they test
    /// another: 512 bytes, the smallest sector size of today's drives.
    pub const SECTOR: u32 = 512;
}

impl FaultVfs {
    /// A `FaultVfs` over `inner`, with no failures scheduled, that counts
    /// directory changes as durable by `profile`'s rules.
    #[must_use]
    pub fn new(inner: impl Vfs, profile: DirProfile) -> Self {
        Self {
            inner: Box::new(inner),
            profile,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// Simulates a power loss and a restart: rewrites the wrapped `Vfs` so
    /// that it holds only what was durable, plus the torn prefixes that
    /// `tear` asks for.
    ///
    /// After it returns:
    ///
    /// - Each file holds its synced bytes, then what `tear` keeps of the
    ///   bytes appended since its last sync, and nothing else.
    /// - Each name is where the [`DirProfile`] leaves it. Under
    ///   [`DirProfile::Unix`], a file created, renamed, or removed since
    ///   the last sync of its directory is back as it was then. If a rename
    ///   between two directories was made durable in only one of them, the
    ///   file survives under both names, as two files.
    /// - Every handle opened before the crash fails with
    ///   [`Other`](io::ErrorKind::Other), and every lock taken before it is
    ///   released.
    /// - What survived counts as synced, so a second crash keeps it.
    ///
    /// The failures scheduled with [`fail_at`](FaultVfs::fail_at) and the
    /// [`op_count`](FaultVfs::op_count) carry on as they were, and the
    /// rewrite itself counts no operation.
    ///
    /// # Errors
    ///
    /// Whatever the wrapped `Vfs` reports while its files are rewritten,
    /// such as a full disk. Some files may then be rewritten and others
    /// not, so the test should stop.
    ///
    /// # Panics
    ///
    /// If `tear` is [`Tear::KeepAlignedPrefix`] with an `align` of 0.
    pub fn crash(&self, tear: Tear) -> Result<(), VfsError> {
        let align = match tear {
            Tear::DropAll => None,
            Tear::KeepAlignedPrefix { align } => {
                assert!(
                    align > 0,
                    "a torn write needs an `align` of at least 1 byte"
                );
                // Every supported target has a 64-bit `usize` (ADR-0006).
                Some(usize::try_from(align).unwrap_or(usize::MAX))
            }
        };
        let mut guard = lock(&self.state);
        let state = &mut *guard;
        state.epoch = state.epoch.saturating_add(1);
        for held in state.locks.drain(..) {
            if let Some(slot) = held.upgrade() {
                drop(lock(&slot).take());
            }
        }

        let mut cut = BTreeSet::new();
        for (id, image) in &mut state.files {
            if image.crash(align) {
                cut.insert(*id);
            }
        }
        let mut survivors = state.durable.clone();
        let mut seen = BTreeSet::new();
        for id in survivors.values_mut() {
            if !seen.insert(*id) {
                let copy = state.files.get(id).cloned().unwrap_or_default();
                *id = state.add(copy);
            }
        }
        let live = std::mem::replace(&mut state.names, survivors.clone());
        state.durable = survivors;
        state.collect();
        self.rewrite(state, &live, &cut)
    }

    /// Makes the wrapped `Vfs` match `state` after a crash. `live` is what
    /// each name led to before the crash, and `cut` holds the files that
    /// lost bytes in it.
    fn rewrite(
        &self,
        state: &State,
        live: &BTreeMap<PathBuf, FileId>,
        cut: &BTreeSet<FileId>,
    ) -> Result<(), VfsError> {
        for key in live.keys() {
            if !state.names.contains_key(key) {
                remove_if_there(&*self.inner, key)?;
            }
        }
        for (key, id) in &state.names {
            if live.get(key) == Some(id) && !cut.contains(id) {
                continue;
            }
            remove_if_there(&*self.inner, key)?;
            let mut file = self.inner.create_new(key)?;
            if let Some(image) = state.files.get(id) {
                file.append(&image.data)?;
            }
            file.sync_data()?;
        }
        Ok(())
    }

    /// Makes the `nth` operation of kind `op` from now on fail with an
    /// error of kind `kind`, without reaching the wrapped `Vfs`. `nth`
    /// counts from 1, the next operation of that kind. The failure fires
    /// once: later operations succeed unless another failure is scheduled
    /// for them. Two failures due on one call fail it once, with the kind
    /// scheduled first.
    ///
    /// A failed operation changes nothing: a failed append writes no byte,
    /// and a failed sync makes nothing durable. A later sync that succeeds
    /// still makes the bytes durable, so `FaultVfs` doesn't model an OS that
    /// discards what a failed sync was writing; ADR-0011 (a failed sync
    /// halts writes) is what keeps the engine from relying on a retry.
    ///
    /// [`Vfs::rename_durable`] is one [`RenameDurable`](OpKind::RenameDurable)
    /// operation, then one [`SyncDir`](OpKind::SyncDir) operation for each
    /// directory it syncs: the target's, then the source's if that is
    /// another one, as `OsVfs` syncs them. A failure scheduled for one of
    /// those syncs leaves the file renamed, but the rename isn't durable in
    /// that directory, and the error names the directory, as `OsVfs`'s
    /// would.
    ///
    /// # Panics
    ///
    /// If `nth` is 0.
    pub fn fail_at(&self, op: OpKind, nth: u64, kind: io::ErrorKind) {
        assert!(
            nth > 0,
            "`nth` counts from 1, the next operation of its kind"
        );
        lock(&self.state).schedule.push(Scheduled {
            op,
            remaining: nth,
            kind,
        });
    }

    /// How many operations this `FaultVfs` has been asked for so far,
    /// including the ones that failed: one for each call of a [`Vfs`],
    /// [`WritableFile`], or [`RandomAccessFile`] method that has an
    /// [`OpKind`], plus one for each directory sync inside
    /// [`Vfs::rename_durable`]. `len`, `is_empty`, and `crash` count none.
    #[must_use]
    pub fn op_count(&self) -> u64 {
        lock(&self.state).ops
    }

    /// Holds the `nth` [`WritableFile::sync_data`] call from now on open:
    /// the thread that makes it waits, before the sync starts, until the
    /// returned [`SyncHold`] is released or dropped. `nth` counts from 1,
    /// the next sync, across every file, as [`fail_at`](Self::fail_at)
    /// counts [`OpKind::SyncData`].
    ///
    /// While the thread waits, `FaultVfs`'s lock is free, so other threads'
    /// operations go on, appends to the same file included. The held call
    /// counts in [`op_count`](Self::op_count) when it is made. A failure
    /// that `fail_at` scheduled for it, or a [`crash`](Self::crash) while
    /// it waits, takes effect once it is released. If the hold is released
    /// before the call is made, the call doesn't wait.
    ///
    /// ```
    /// use std::path::Path;
    /// use std::thread;
    /// use std::time::Duration;
    ///
    /// use softshell_platform::fault::{DirProfile, FaultVfs};
    /// use softshell_platform::mem::MemVfs;
    /// use softshell_platform::vfs::Vfs;
    ///
    /// let vfs = FaultVfs::new(MemVfs::new(), DirProfile::Unix);
    /// vfs.create_dir_all(Path::new("db"))?;
    /// let mut wal = vfs.create_new(Path::new("db/000001.wal"))?;
    /// wal.append(b"commit 1;")?;
    ///
    /// let hold = vfs.hold_sync(1);
    /// let syncer = thread::spawn(move || wal.sync_data());
    /// assert!(hold.wait_reached(Duration::from_secs(10)));
    /// // The sync hasn't started: nothing is durable yet.
    /// hold.release();
    /// syncer.join().map_err(|_| "the syncing thread panicked")??;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Panics
    ///
    /// If `nth` is 0.
    pub fn hold_sync(&self, nth: u64) -> SyncHold {
        assert!(nth > 0, "`nth` counts from 1, the next sync");
        let gate = Arc::new(Gate::default());
        lock(&self.state).holds.push(PendingHold {
            remaining: nth,
            gate: Arc::clone(&gate),
        });
        SyncHold { gate }
    }

    /// Counts one operation of kind `op` on `path`, and fails it if a
    /// failure is due. The lock is held until the operation is done, so
    /// operations and crashes happen one at a time.
    fn begin(&self, op: OpKind, path: &Path) -> Result<MutexGuard<'_, State>, VfsError> {
        let mut state = lock(&self.state);
        state
            .begin(op)
            .map_err(|error| VfsError::io(op, path, error))?;
        Ok(state)
    }

    fn writer(
        &self,
        state: &State,
        inner: Box<dyn WritableFile>,
        id: FileId,
        path: &Path,
    ) -> Box<dyn WritableFile> {
        Box::new(FaultWritableFile {
            state: Arc::clone(&self.state),
            inner,
            id,
            epoch: state.epoch,
            path: path.to_path_buf(),
        })
    }
}

impl Vfs for FaultVfs {
    fn create_new(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        let mut state = self.begin(OpKind::CreateNew, path)?;
        let inner = self.inner.create_new(path)?;
        let id = state.add(Image::default());
        state.name(&key(path), Some(id), self.profile);
        state.collect();
        Ok(self.writer(&state, inner, id, path))
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        let key = key(path);
        let mut state = self.begin(OpKind::OpenAppend, path)?;
        state.track(&*self.inner, &key, path);
        let inner = self.inner.open_append(path)?;
        // An untracked file gets an ID with no image, so its appends aren't
        // recorded and a crash leaves it alone.
        let id = match state.names.get(&key) {
            Some(id) => *id,
            None => state.new_id(),
        };
        Ok(self.writer(&state, inner, id, path))
    }

    fn open_read(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>, VfsError> {
        let state = self.begin(OpKind::OpenRead, path)?;
        let inner = self.inner.open_read(path)?;
        Ok(Arc::new(FaultRandomAccessFile {
            state: Arc::clone(&self.state),
            inner,
            epoch: state.epoch,
            path: path.to_path_buf(),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), VfsError> {
        let key = key(path);
        let mut state = self.begin(OpKind::Remove, path)?;
        state.track(&*self.inner, &key, path);
        self.inner.remove(path)?;
        state.name(&key, None, self.profile);
        state.collect();
        Ok(())
    }

    fn rename_durable(&self, from: &Path, to: &Path) -> Result<(), VfsError> {
        let (from_key, to_key) = (key(from), key(to));
        let mut state = lock(&self.state);
        state
            .begin(OpKind::RenameDurable)
            .map_err(|error| VfsError::rename(from, to, error))?;
        state.track(&*self.inner, &from_key, from);
        state.track(&*self.inner, &to_key, to);
        match self.inner.rename_durable(from, to) {
            Ok(()) => state.rename(&from_key, &to_key, self.profile),
            Err(error) if error.op() == OpKind::RenameDurable => return Err(error),
            // The rename happened, but the wrapped `Vfs` couldn't sync it,
            // so it isn't durable.
            Err(error) => {
                state.rename(&from_key, &to_key, self.profile);
                return Err(error);
            }
        }
        let to_dir = parent_dir(to);
        let from_dir = parent_dir(from);
        let other_dir = (from_dir != to_dir).then_some(from_dir);
        for dir in std::iter::once(to_dir).chain(other_dir) {
            state
                .begin(OpKind::SyncDir)
                .map_err(|error| VfsError::io(OpKind::SyncDir, dir, error))?;
            state.sync_dir(&key(dir));
        }
        Ok(())
    }

    fn sync_dir(&self, dir: &Path) -> Result<(), VfsError> {
        let mut state = self.begin(OpKind::SyncDir, dir)?;
        self.inner.sync_dir(dir)?;
        state.sync_dir(&key(dir));
        Ok(())
    }

    fn create_dir_all(&self, dir: &Path) -> Result<(), VfsError> {
        let _state = self.begin(OpKind::CreateDirAll, dir)?;
        self.inner.create_dir_all(dir)
    }

    fn list_dir(&self, dir: &Path) -> Result<Vec<OsString>, VfsError> {
        let _state = self.begin(OpKind::ListDir, dir)?;
        self.inner.list_dir(dir)
    }

    fn file_size(&self, path: &Path) -> Result<u64, VfsError> {
        let _state = self.begin(OpKind::FileSize, path)?;
        self.inner.file_size(path)
    }

    fn lock_exclusive(&self, path: &Path) -> Result<FileLock, VfsError> {
        let key = key(path);
        let mut state = self.begin(OpKind::LockExclusive, path)?;
        state.track(&*self.inner, &key, path);
        let held = self.inner.lock_exclusive(path)?;
        if !state.names.contains_key(&key) {
            // Taking the lock created the file.
            let id = state.add(Image::default());
            state.name(&key, Some(id), self.profile);
            state.collect();
        }
        // The caller's lock holds the wrapped one through `slot`, and a
        // crash empties the slot, which releases it.
        let slot = Arc::new(Mutex::new(Some(held)));
        state.locks.retain(|held| held.strong_count() > 0);
        state.locks.push(Arc::downgrade(&slot));
        Ok(FileLock::new(path, slot))
    }
}

impl fmt::Debug for FaultVfs {
    /// Shows no paths or contents, which may be large or hold user data.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FaultVfs")
            .field("profile", &self.profile)
            .finish_non_exhaustive()
    }
}

/// A [`WritableFile::sync_data`] call that [`FaultVfs::hold_sync`] holds
/// open. [`release`](Self::release) lets it go on, and so does dropping
/// the hold.
#[must_use = "dropping a `SyncHold` releases it at once"]
pub struct SyncHold {
    gate: Arc<Gate>,
}

impl SyncHold {
    /// Waits until a thread is held at this sync, for at most `timeout`,
    /// and returns whether one is.
    pub fn wait_reached(&self, timeout: Duration) -> bool {
        let state = lock(&self.gate.state);
        let (state, _) = self
            .gate
            .changed
            .wait_timeout_while(state, timeout, |state| *state == GateState::Armed)
            .unwrap_or_else(PoisonError::into_inner);
        *state == GateState::Reached
    }

    /// Lets the held sync go on, or the sync to come not wait at all.
    pub fn release(self) {
        // `Drop` releases the gate.
    }
}

impl Drop for SyncHold {
    fn drop(&mut self) {
        *lock(&self.gate.state) = GateState::Released;
        self.gate.changed.notify_all();
    }
}

impl fmt::Debug for SyncHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncHold")
            .field("state", &*lock(&self.gate.state))
            .finish()
    }
}

/// Where a [`SyncHold`] stands, shared with the thread it holds.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

impl Gate {
    /// Called by the held thread: marks the gate reached, then waits until
    /// it is released.
    fn pass(&self) {
        let mut state = lock(&self.state);
        if *state == GateState::Armed {
            *state = GateState::Reached;
            self.changed.notify_all();
        }
        while *state != GateState::Released {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum GateState {
    /// No thread has reached the sync yet.
    #[default]
    Armed,
    /// A thread waits at it.
    Reached,
    /// The hold is released: the sync goes on, or won't wait.
    Released,
}

/// A hold that [`FaultVfs::hold_sync`] scheduled.
struct PendingHold {
    /// The syncs until it holds one, the held one included: at least 1.
    remaining: u64,
    gate: Arc<Gate>,
}

/// How `FaultVfs` names a path: its components without `.`, so `./db/a`
/// and `db/a` are one key.
fn key(path: &Path) -> PathBuf {
    path.components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect()
}

/// Removes the file at `path` from `inner`, if one is there.
fn remove_if_there(inner: &dyn Vfs, path: &Path) -> Result<(), VfsError> {
    match inner.remove(path) {
        Err(error) if error.kind() == VfsErrorKind::Io(io::ErrorKind::NotFound) => Ok(()),
        result => result,
    }
}

/// Every byte of the file at `path` in `inner`, or `None` if it can't be
/// read.
fn read_whole(inner: &dyn Vfs, path: &Path) -> Option<Vec<u8>> {
    let reader = inner.open_read(path).ok()?;
    let mut data = vec![0; usize::try_from(reader.len()).ok()?];
    reader.read_exact_at(0, &mut data).ok()?;
    Some(data)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // No code panics while holding these locks, so they are never
    // poisoned.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A file `FaultVfs` tracks, whatever names lead to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct FileId(u64);

/// What `FaultVfs` keeps beside the wrapped `Vfs`.
#[derive(Default)]
struct State {
    /// The file each name leads to now.
    names: BTreeMap<PathBuf, FileId>,
    /// The file each name would lead to after a crash.
    durable: BTreeMap<PathBuf, FileId>,
    /// Each file that a name leads to, now or after a crash.
    files: BTreeMap<FileId, Image>,
    next_id: u64,
    /// The number of crashes so far. A handle opened before the last one
    /// is stale.
    epoch: u64,
    /// The operations so far.
    ops: u64,
    schedule: Vec<Scheduled>,
    /// The holds that haven't reached their sync yet.
    holds: Vec<PendingHold>,
    /// Each lock taken since the last crash, if its caller still holds it.
    locks: Vec<Weak<LockSlot>>,
}

/// A wrapped lock that a crash can release.
type LockSlot = Mutex<Option<FileLock>>;

/// A failure that [`FaultVfs::fail_at`] scheduled.
struct Scheduled {
    op: OpKind,
    /// The operations of kind `op` until it fires, the one it fails
    /// included: at least 1.
    remaining: u64,
    kind: io::ErrorKind,
}

impl State {
    /// Counts one operation of kind `op`, and returns the error of the
    /// failure due on it, if there is one.
    fn begin(&mut self, op: OpKind) -> io::Result<()> {
        self.ops = self.ops.saturating_add(1);
        let mut due = None;
        self.schedule.retain_mut(|scheduled| {
            if scheduled.op != op {
                return true;
            }
            scheduled.remaining = scheduled.remaining.saturating_sub(1);
            if scheduled.remaining > 0 {
                return true;
            }
            due.get_or_insert(scheduled.kind);
            false
        });
        match due {
            Some(kind) => Err(io::Error::new(kind, "injected by FaultVfs")),
            None => Ok(()),
        }
    }

    /// Counts one sync for every pending hold, and returns the gate of the
    /// first hold due on it, if one is. Two holds due on one sync hold it
    /// once, until the first scheduled is released.
    fn take_hold(&mut self) -> Option<Arc<Gate>> {
        let mut due = None;
        self.holds.retain_mut(|hold| {
            hold.remaining = hold.remaining.saturating_sub(1);
            if hold.remaining > 0 {
                return true;
            }
            due.get_or_insert_with(|| Arc::clone(&hold.gate));
            false
        });
        due
    }

    /// Fails if a crash happened since a handle opened in `epoch`.
    fn check_epoch(&self, epoch: u64) -> io::Result<()> {
        if epoch == self.epoch {
            Ok(())
        } else {
            Err(io::Error::other(
                "the handle was opened before a simulated crash",
            ))
        }
    }

    fn new_id(&mut self) -> FileId {
        let id = FileId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    fn add(&mut self, image: Image) -> FileId {
        let id = self.new_id();
        self.files.insert(id, image);
        id
    }

    /// Starts tracking the file at `path`, under `key`, if no name leads
    /// to a tracked file there. Such a file was in the wrapped `Vfs`
    /// before, so it is durable as it is. A file that can't be read, or
    /// isn't there, stays untracked: the operation that follows reports
    /// any error, and a crash leaves an untracked file alone.
    fn track(&mut self, inner: &dyn Vfs, key: &Path, path: &Path) {
        if self.names.contains_key(key) {
            return;
        }
        let Some(data) = read_whole(inner, path) else {
            return;
        };
        let id = self.add(Image::durable(data));
        self.names.insert(key.to_path_buf(), id);
        self.durable.insert(key.to_path_buf(), id);
    }

    /// Points the name `key` at the file `id`, or at none, now, and under
    /// [`DirProfile::Ntfs`] durably too.
    fn name(&mut self, key: &Path, id: Option<FileId>, profile: DirProfile) {
        set(&mut self.names, key, id);
        match profile {
            DirProfile::Unix => {}
            DirProfile::Ntfs => set(&mut self.durable, key, id),
        }
    }

    fn rename(&mut self, from: &Path, to: &Path, profile: DirProfile) {
        let moved = self.names.get(from).copied();
        self.name(from, None, profile);
        self.name(to, moved, profile);
        self.collect();
    }

    /// Makes every name in the directory `dir` durable as it is now.
    fn sync_dir(&mut self, dir: &Path) {
        let in_dir = |key: &PathBuf| key.parent() == Some(dir);
        self.durable.retain(|key, _| !in_dir(key));
        let entries = self.names.iter().filter(|(key, _)| in_dir(key));
        self.durable
            .extend(entries.map(|(key, id)| (key.clone(), *id)));
        self.collect();
    }

    /// Drops the files that no name leads to, now or after a crash. The
    /// handles still open on them write to the wrapped `Vfs` only.
    fn collect(&mut self) {
        let named: BTreeSet<FileId> = self
            .names
            .values()
            .chain(self.durable.values())
            .copied()
            .collect();
        self.files.retain(|id, _| named.contains(id));
    }
}

fn set(map: &mut BTreeMap<PathBuf, FileId>, key: &Path, id: Option<FileId>) {
    match id {
        Some(id) => map.insert(key.to_path_buf(), id),
        None => map.remove(key),
    };
}

/// `FaultVfs`'s copy of one file.
#[derive(Clone, Default)]
struct Image {
    /// Every byte appended, synced or not.
    data: Vec<u8>,
    /// How many bytes of `data` are durable.
    synced: usize,
    /// Where the last write since the last sync starts, if there is one.
    last_write: Option<usize>,
}

impl Image {
    /// A file whose bytes are all durable.
    fn durable(data: Vec<u8>) -> Self {
        Self {
            synced: data.len(),
            data,
            last_write: None,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.last_write = Some(self.data.len());
            self.data.extend_from_slice(bytes);
        }
    }

    fn sync(&mut self) {
        self.synced = self.data.len();
        self.last_write = None;
    }

    /// Cuts the file to what a crash leaves, tearing the last write at
    /// `align` if it is given, and returns whether it lost bytes.
    fn crash(&mut self, align: Option<usize>) -> bool {
        let end = self.data.len();
        let keep = match (align, self.last_write) {
            // `align` is at least 1, and a write since the last sync starts
            // at or after the synced bytes end.
            (Some(align), Some(start)) => (end / align * align).max(start),
            (_, _) => self.synced,
        };
        self.data.truncate(keep);
        self.sync();
        keep != end
    }
}

/// Counts one operation of kind `op` by a handle opened in `epoch`, waits
/// with the lock released if a [`SyncHold`] holds it, and then fails it if
/// a failure is due or a crash has happened since.
fn start<'s>(
    state: &'s Mutex<State>,
    epoch: u64,
    path: &Path,
    op: OpKind,
) -> Result<MutexGuard<'s, State>, VfsError> {
    let mut guard = lock(state);
    let due = guard.begin(op);
    let hold = if op == OpKind::SyncData {
        guard.take_hold()
    } else {
        None
    };
    if let Some(gate) = hold {
        drop(guard);
        gate.pass();
        guard = lock(state);
    }
    due.and_then(|()| guard.check_epoch(epoch))
        .map_err(|error| VfsError::io(op, path, error))?;
    Ok(guard)
}

struct FaultWritableFile {
    state: Arc<Mutex<State>>,
    inner: Box<dyn WritableFile>,
    /// The file in `State::files` that the appends and syncs go to. It may
    /// have none: no name leads to it any more, or it was never tracked.
    id: FileId,
    /// The crash count when the handle opened.
    epoch: u64,
    /// The path the file was opened by, for errors.
    path: PathBuf,
}

impl WritableFile for FaultWritableFile {
    fn append(&mut self, bytes: &[u8]) -> Result<(), VfsError> {
        let mut state = start(&self.state, self.epoch, &self.path, OpKind::Append)?;
        self.inner.append(bytes)?;
        if let Some(image) = state.files.get_mut(&self.id) {
            image.append(bytes);
        }
        Ok(())
    }

    fn sync_data(&mut self) -> Result<(), VfsError> {
        let mut state = start(&self.state, self.epoch, &self.path, OpKind::SyncData)?;
        self.inner.sync_data()?;
        if let Some(image) = state.files.get_mut(&self.id) {
            image.sync();
        }
        Ok(())
    }

    fn len(&self) -> u64 {
        self.inner.len()
    }
}

struct FaultRandomAccessFile {
    state: Arc<Mutex<State>>,
    inner: Arc<dyn RandomAccessFile>,
    /// The crash count when the handle opened.
    epoch: u64,
    /// The path the file was opened by, for errors.
    path: PathBuf,
}

impl RandomAccessFile for FaultRandomAccessFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VfsError> {
        // The lock is released before the read, so many threads can read
        // at once, as they can from the wrapped `Vfs`.
        drop(start(
            &self.state,
            self.epoch,
            &self.path,
            OpKind::ReadExactAt,
        )?);
        self.inner.read_exact_at(offset, buf)
    }

    fn len(&self) -> u64 {
        self.inner.len()
    }
}

#[cfg(test)]
mod tests {
    use softshell_core::rng::Pcg32;
    use softshell_core::testing::check_sized;

    use super::*;
    use crate::mem::MemVfs;

    const PROFILES: [DirProfile; 2] = [DirProfile::Unix, DirProfile::Ntfs];
    const NOT_FOUND: VfsErrorKind = VfsErrorKind::Io(io::ErrorKind::NotFound);
    const STALE: VfsErrorKind = VfsErrorKind::Io(io::ErrorKind::Other);

    /// A `FaultVfs` over a `MemVfs`, with the directory `db` in it.
    fn fault_vfs(profile: DirProfile) -> FaultVfs {
        let vfs = FaultVfs::new(MemVfs::new(), profile);
        vfs.create_dir_all(Path::new("db")).unwrap();
        vfs
    }

    fn db(name: &str) -> PathBuf {
        Path::new("db").join(name)
    }

    /// The bytes of the file at `path`, or `None` if no file is there.
    fn contents(vfs: &dyn Vfs, path: &Path) -> Option<Vec<u8>> {
        let reader = match vfs.open_read(path) {
            Ok(reader) => reader,
            Err(error) => {
                assert_eq!(error.kind(), NOT_FOUND, "open {}", path.display());
                return None;
            }
        };
        let mut buf = vec![0; usize::try_from(reader.len()).unwrap()];
        reader.read_exact_at(0, &mut buf).unwrap();
        Some(buf)
    }

    fn listed(vfs: &dyn Vfs, dir: &str) -> Vec<String> {
        vfs.list_dir(Path::new(dir))
            .unwrap()
            .into_iter()
            .map(|name| name.into_string().unwrap())
            .collect()
    }

    /// Creates `path` holding `bytes`, with its bytes and its name durable.
    fn write_durable(vfs: &dyn Vfs, path: &Path, bytes: &[u8]) {
        let mut file = vfs.create_new(path).unwrap();
        file.append(bytes).unwrap();
        file.sync_data().unwrap();
        vfs.sync_dir(parent_dir(path)).unwrap();
    }

    #[track_caller]
    fn assert_fails<T>(result: Result<T, VfsError>, op: OpKind, path: &Path, kind: VfsErrorKind) {
        match result {
            Ok(_) => panic!("{op:?} on {} succeeded, expected {kind:?}", path.display()),
            Err(error) => assert_eq!((error.op(), error.path(), error.kind()), (op, path, kind)),
        }
    }

    #[test]
    fn crash_drops_exactly_the_unsynced_writes() {
        for profile in PROFILES {
            let vfs = fault_vfs(profile);
            let dir = Path::new("db");
            // `a`: synced bytes in two writes, then unsynced ones in two.
            let mut a = vfs.create_new(&db("a")).unwrap();
            a.append(b"synced").unwrap();
            a.append(b" too").unwrap();
            a.sync_data().unwrap();
            a.append(b", lost").unwrap();
            a.append(b", also lost").unwrap();
            // `b`: a durable name, with nothing synced.
            let mut b = vfs.create_new(&db("b")).unwrap();
            b.append(b"lost").unwrap();
            // `c`: a sync through a second handle covers the first one's
            // bytes too, and the first one's later bytes are lost.
            let mut c = vfs.create_new(&db("c")).unwrap();
            c.append(b"first, ").unwrap();
            let mut c2 = vfs.open_append(&db("c")).unwrap();
            c2.append(b"second").unwrap();
            c2.sync_data().unwrap();
            c.append(b", lost").unwrap();
            // `d`: everything synced.
            write_durable(&vfs, &db("d"), b"all synced");
            vfs.sync_dir(dir).unwrap();

            vfs.crash(Tear::DropAll).unwrap();
            assert_eq!(listed(&vfs, "db"), ["a", "b", "c", "d"], "{profile:?}");
            assert_eq!(contents(&vfs, &db("a")).unwrap(), b"synced too");
            assert_eq!(contents(&vfs, &db("b")).unwrap(), b"");
            assert_eq!(contents(&vfs, &db("c")).unwrap(), b"first, second");
            assert_eq!(contents(&vfs, &db("d")).unwrap(), b"all synced");
            assert_eq!(vfs.file_size(&db("a")).unwrap(), 10);

            // What survived is durable, so a second crash keeps it.
            vfs.crash(Tear::DropAll).unwrap();
            assert_eq!(contents(&vfs, &db("a")).unwrap(), b"synced too");
            assert_eq!(contents(&vfs, &db("c")).unwrap(), b"first, second");
        }
    }

    #[test]
    fn crash_keeps_an_aligned_torn_prefix() {
        let vfs = fault_vfs(DirProfile::Ntfs);
        let write = |name: &str, synced: &[u8], unsynced: &[&[u8]]| {
            let mut file = vfs.create_new(&db(name)).unwrap();
            file.append(synced).unwrap();
            file.sync_data().unwrap();
            for part in unsynced {
                file.append(part).unwrap();
            }
        };
        // The last write covers offsets 6..11, so it keeps 6..8.
        write("a", b"0123", &[b"45", b"6789A"]);
        // The last write ends at offset 8, so it is kept whole.
        write("b", b"0123", &[b"4567"]);
        // The last write, 5..6, holds no multiple of 4, so it is dropped,
        // and the write before it is kept whole.
        write("c", b"", &[b"abcde", b"f"]);
        // Nothing unsynced, so nothing changes.
        write("d", b"xyz", &[]);
        // An empty append is no write: the last write is still `45`.
        write("e", b"0123", &[b"45", b""]);

        vfs.crash(Tear::KeepAlignedPrefix { align: 4 }).unwrap();
        assert_eq!(contents(&vfs, &db("a")).unwrap(), b"01234567");
        assert_eq!(contents(&vfs, &db("b")).unwrap(), b"01234567");
        assert_eq!(contents(&vfs, &db("c")).unwrap(), b"abcde");
        assert_eq!(contents(&vfs, &db("d")).unwrap(), b"xyz");
        assert_eq!(contents(&vfs, &db("e")).unwrap(), b"0123");
    }

    #[test]
    fn a_torn_write_keeps_whole_sectors() {
        let vfs = fault_vfs(DirProfile::Ntfs);
        let mut file = vfs.create_new(&db("000009.wal")).unwrap();
        file.append(&[1; 100]).unwrap();
        file.sync_data().unwrap();
        // The write covers offsets 100..1100: the sectors that end at 512
        // and 1024 reached the disk, and the one after them didn't.
        file.append(&[2; 1000]).unwrap();
        vfs.crash(Tear::KeepAlignedPrefix {
            align: Tear::SECTOR,
        })
        .unwrap();
        let mut want = vec![1; 100];
        want.resize(1024, 2);
        assert_eq!(contents(&vfs, &db("000009.wal")).unwrap(), want);
    }

    #[test]
    #[should_panic(expected = "a torn write needs an `align` of at least 1 byte")]
    fn a_tear_needs_an_align_of_at_least_one() {
        let vfs = fault_vfs(DirProfile::Unix);
        let _ = vfs.crash(Tear::KeepAlignedPrefix { align: 0 });
    }

    #[test]
    fn directory_operations_follow_the_profile() {
        for profile in PROFILES {
            let vfs = fault_vfs(profile);
            write_durable(&vfs, &db("kept"), b"kept");
            write_durable(&vfs, &db("removed"), b"removed");
            write_durable(&vfs, &db("old"), b"renamed");
            // A rename is durable when it returns, under both profiles.
            vfs.rename_durable(&db("old"), &db("renamed")).unwrap();
            // These two are durable only after `sync_dir` under `Unix`.
            let mut created = vfs.create_new(&db("created")).unwrap();
            created.append(b"created").unwrap();
            created.sync_data().unwrap();
            vfs.remove(&db("removed")).unwrap();
            // A sync of another directory doesn't cover them.
            vfs.create_dir_all(Path::new("db/tmp")).unwrap();
            vfs.sync_dir(Path::new("db/tmp")).unwrap();

            vfs.crash(Tear::DropAll).unwrap();
            assert_eq!(contents(&vfs, &db("kept")).unwrap(), b"kept");
            assert_eq!(contents(&vfs, &db("renamed")).unwrap(), b"renamed");
            match profile {
                DirProfile::Unix => {
                    assert_eq!(listed(&vfs, "db"), ["kept", "removed", "renamed", "tmp"]);
                    assert_eq!(contents(&vfs, &db("removed")).unwrap(), b"removed");
                }
                DirProfile::Ntfs => {
                    assert_eq!(listed(&vfs, "db"), ["created", "kept", "renamed", "tmp"]);
                    assert_eq!(contents(&vfs, &db("created")).unwrap(), b"created");
                }
            }

            // Once the directory is synced, the changes survive a crash
            // under both profiles.
            let mut created = vfs.create_new(&db("created2")).unwrap();
            created.append(b"x").unwrap();
            created.sync_data().unwrap();
            vfs.remove(&db("kept")).unwrap();
            vfs.sync_dir(Path::new("./db/")).unwrap();
            vfs.crash(Tear::DropAll).unwrap();
            assert!(listed(&vfs, "db").contains(&"created2".to_owned()));
            assert!(!listed(&vfs, "db").contains(&"kept".to_owned()));
        }
    }

    #[test]
    fn a_removed_file_comes_back_with_what_its_open_handle_synced() {
        let vfs = fault_vfs(DirProfile::Unix);
        write_durable(&vfs, &db("000003.wal"), b"one;");
        let mut wal = vfs.open_append(&db("000003.wal")).unwrap();
        vfs.remove(&db("000003.wal")).unwrap();
        wal.append(b"two;").unwrap();
        wal.sync_data().unwrap();
        wal.append(b"three;").unwrap();
        vfs.crash(Tear::DropAll).unwrap();
        assert_eq!(contents(&vfs, &db("000003.wal")).unwrap(), b"one;two;");
    }

    #[test]
    fn a_recreated_name_comes_back_as_the_old_file() {
        let vfs = fault_vfs(DirProfile::Unix);
        write_durable(&vfs, &db("CURRENT"), b"old");
        vfs.remove(&db("CURRENT")).unwrap();
        let mut new = vfs.create_new(&db("CURRENT")).unwrap();
        new.append(b"new").unwrap();
        new.sync_data().unwrap();
        vfs.crash(Tear::DropAll).unwrap();
        assert_eq!(contents(&vfs, &db("CURRENT")).unwrap(), b"old");
    }

    #[test]
    fn scheduled_failures_fire_on_the_nth_call() {
        let vfs = fault_vfs(DirProfile::Unix);
        let path = db("a");
        let full = VfsErrorKind::Io(io::ErrorKind::StorageFull);
        let mut file = vfs.create_new(&path).unwrap();
        vfs.fail_at(OpKind::SyncData, 3, io::ErrorKind::StorageFull);
        for _ in 0..2 {
            file.append(b"x").unwrap();
            file.sync_data().unwrap();
        }
        file.append(b"y").unwrap();
        assert_fails(file.sync_data(), OpKind::SyncData, &path, full);
        // It fires once.
        file.sync_data().unwrap();
        file.sync_data().unwrap();

        // `nth` counts from the call to `fail_at`, and each failure counts
        // the calls of its own kind only.
        vfs.fail_at(OpKind::FileSize, 2, io::ErrorKind::PermissionDenied);
        vfs.fail_at(OpKind::FileSize, 3, io::ErrorKind::TimedOut);
        vfs.list_dir(Path::new("db")).unwrap();
        vfs.file_size(&path).unwrap();
        let denied = VfsErrorKind::Io(io::ErrorKind::PermissionDenied);
        assert_fails(vfs.file_size(&path), OpKind::FileSize, &path, denied);
        let timed_out = VfsErrorKind::Io(io::ErrorKind::TimedOut);
        assert_fails(vfs.file_size(&path), OpKind::FileSize, &path, timed_out);
        // The file holds `xxy`.
        assert_eq!(vfs.file_size(&path).unwrap(), 3);

        // Two failures due on one call fail it once, with the first kind.
        vfs.fail_at(OpKind::FileSize, 1, io::ErrorKind::Interrupted);
        vfs.fail_at(OpKind::FileSize, 1, io::ErrorKind::TimedOut);
        let interrupted = VfsErrorKind::Io(io::ErrorKind::Interrupted);
        assert_fails(vfs.file_size(&path), OpKind::FileSize, &path, interrupted);
        assert_eq!(vfs.file_size(&path).unwrap(), 3);

        // The injected error says where it came from.
        vfs.fail_at(OpKind::ListDir, 1, io::ErrorKind::Other);
        let error = vfs.list_dir(Path::new("db")).unwrap_err();
        let source = std::error::Error::source(&error).map(ToString::to_string);
        assert_eq!(source.as_deref(), Some("injected by FaultVfs"));
    }

    #[test]
    fn every_operation_can_fail_and_then_changes_nothing() {
        let kind = io::ErrorKind::Other;
        let failed = VfsErrorKind::Io(kind);
        let vfs = fault_vfs(DirProfile::Unix);
        write_durable(&vfs, &db("a"), b"abc");
        let path = db("a");

        vfs.fail_at(OpKind::CreateNew, 1, kind);
        assert_fails(
            vfs.create_new(&db("b")),
            OpKind::CreateNew,
            &db("b"),
            failed,
        );
        vfs.fail_at(OpKind::OpenAppend, 1, kind);
        assert_fails(vfs.open_append(&path), OpKind::OpenAppend, &path, failed);
        vfs.fail_at(OpKind::OpenRead, 1, kind);
        assert_fails(vfs.open_read(&path), OpKind::OpenRead, &path, failed);
        vfs.fail_at(OpKind::Remove, 1, kind);
        assert_fails(vfs.remove(&path), OpKind::Remove, &path, failed);
        vfs.fail_at(OpKind::CreateDirAll, 1, kind);
        let tmp = db("tmp");
        assert_fails(vfs.create_dir_all(&tmp), OpKind::CreateDirAll, &tmp, failed);
        vfs.fail_at(OpKind::ListDir, 1, kind);
        let dir = Path::new("db");
        assert_fails(vfs.list_dir(dir), OpKind::ListDir, dir, failed);
        vfs.fail_at(OpKind::FileSize, 1, kind);
        assert_fails(vfs.file_size(&path), OpKind::FileSize, &path, failed);
        let lock_path = db("LOCK");
        vfs.fail_at(OpKind::LockExclusive, 1, kind);
        assert_fails(
            vfs.lock_exclusive(&lock_path),
            OpKind::LockExclusive,
            &lock_path,
            failed,
        );

        vfs.fail_at(OpKind::RenameDurable, 1, kind);
        let error = vfs.rename_durable(&path, &db("b")).unwrap_err();
        assert_eq!(
            (error.op(), error.path(), error.target(), error.kind()),
            (OpKind::RenameDurable, &*path, Some(&*db("b")), failed)
        );
        assert_eq!(listed(&vfs, "db"), ["a"]);

        let mut file = vfs.open_append(&path).unwrap();
        vfs.fail_at(OpKind::Append, 1, kind);
        assert_fails(file.append(b"def"), OpKind::Append, &path, failed);
        assert_eq!((file.len(), vfs.file_size(&path).unwrap()), (3, 3));
        let reader = vfs.open_read(&path).unwrap();
        vfs.fail_at(OpKind::ReadExactAt, 1, kind);
        assert_fails(
            reader.read_exact_at(0, &mut [0; 1]),
            OpKind::ReadExactAt,
            &path,
            failed,
        );

        // A failed sync makes nothing durable.
        file.append(b"def").unwrap();
        vfs.fail_at(OpKind::SyncData, 1, kind);
        assert_fails(file.sync_data(), OpKind::SyncData, &path, failed);
        let mut created = vfs.create_new(&db("c")).unwrap();
        created.sync_data().unwrap();
        vfs.fail_at(OpKind::SyncDir, 1, kind);
        assert_fails(vfs.sync_dir(dir), OpKind::SyncDir, dir, failed);

        vfs.crash(Tear::DropAll).unwrap();
        assert_eq!(listed(&vfs, "db"), ["a"]);
        assert_eq!(contents(&vfs, &path).unwrap(), b"abc");
        drop(vfs.lock_exclusive(&lock_path).unwrap());
    }

    #[test]
    #[should_panic(expected = "`nth` counts from 1, the next operation of its kind")]
    fn fail_at_refuses_zero() {
        fault_vfs(DirProfile::Unix).fail_at(OpKind::SyncData, 0, io::ErrorKind::Other);
    }

    #[test]
    fn a_failed_sync_inside_a_rename_reports_the_directory() {
        let kind = io::ErrorKind::Other;
        let vfs = fault_vfs(DirProfile::Unix);
        write_durable(&vfs, &db("CURRENT"), b"MANIFEST-000001\n");
        let mut tmp = vfs.create_new(&db("CURRENT.tmp")).unwrap();
        tmp.append(b"MANIFEST-000002\n").unwrap();
        tmp.sync_data().unwrap();

        vfs.fail_at(OpKind::SyncDir, 1, kind);
        let error = vfs
            .rename_durable(&db("CURRENT.tmp"), &db("CURRENT"))
            .unwrap_err();
        assert_eq!(
            (error.op(), error.path(), error.target(), error.kind()),
            (
                OpKind::SyncDir,
                Path::new("db"),
                None,
                VfsErrorKind::Io(kind)
            )
        );
        // The file has its new name now, but a crash undoes the rename.
        assert_eq!(listed(&vfs, "db"), ["CURRENT"]);
        assert_eq!(
            contents(&vfs, &db("CURRENT")).unwrap(),
            b"MANIFEST-000002\n"
        );
        vfs.crash(Tear::DropAll).unwrap();
        assert_eq!(listed(&vfs, "db"), ["CURRENT"]);
        assert_eq!(
            contents(&vfs, &db("CURRENT")).unwrap(),
            b"MANIFEST-000001\n"
        );

        // A bare name is in the working directory, `.`, as `OsVfs` says.
        vfs.create_new(Path::new("IDENTITY.tmp")).unwrap();
        vfs.fail_at(OpKind::SyncDir, 1, kind);
        let error = vfs
            .rename_durable(Path::new("IDENTITY.tmp"), Path::new("IDENTITY"))
            .unwrap_err();
        assert_eq!(
            (error.op(), error.path()),
            (OpKind::SyncDir, Path::new("."))
        );
    }

    #[test]
    fn a_rename_made_durable_in_one_directory_leaves_two_files() {
        let vfs = fault_vfs(DirProfile::Unix);
        vfs.create_dir_all(Path::new("db/tmp")).unwrap();
        write_durable(&vfs, Path::new("db/tmp/000007.sst"), b"table");
        // The target's directory syncs, and the source's doesn't.
        vfs.fail_at(OpKind::SyncDir, 2, io::ErrorKind::Other);
        let error = vfs
            .rename_durable(Path::new("db/tmp/000007.sst"), &db("000007.sst"))
            .unwrap_err();
        assert_eq!(
            (error.op(), error.path()),
            (OpKind::SyncDir, Path::new("db/tmp"))
        );

        vfs.crash(Tear::DropAll).unwrap();
        assert_eq!(listed(&vfs, "db"), ["000007.sst", "tmp"]);
        assert_eq!(listed(&vfs, "db/tmp"), ["000007.sst"]);
        // They are two files: an append to one leaves the other alone, and
        // a crash cuts each one by its own syncs.
        let mut file = vfs.open_append(&db("000007.sst")).unwrap();
        file.append(b"+").unwrap();
        file.sync_data().unwrap();
        let mut other = vfs.open_append(Path::new("db/tmp/000007.sst")).unwrap();
        other.append(b"-").unwrap();
        vfs.crash(Tear::DropAll).unwrap();
        assert_eq!(contents(&vfs, &db("000007.sst")).unwrap(), b"table+");
        let other = contents(&vfs, Path::new("db/tmp/000007.sst")).unwrap();
        assert_eq!(other, b"table");
    }

    #[test]
    fn a_crash_makes_older_handles_fail() {
        let vfs = fault_vfs(DirProfile::Ntfs);
        let path = db("a");
        let mut writer = vfs.create_new(&path).unwrap();
        writer.append(b"x").unwrap();
        writer.sync_data().unwrap();
        let reader = vfs.open_read(&path).unwrap();

        vfs.crash(Tear::DropAll).unwrap();
        assert_fails(writer.append(b"y"), OpKind::Append, &path, STALE);
        assert_fails(writer.sync_data(), OpKind::SyncData, &path, STALE);
        assert_fails(
            reader.read_exact_at(0, &mut [0; 1]),
            OpKind::ReadExactAt,
            &path,
            STALE,
        );
        assert_eq!((writer.len(), reader.len()), (1, 1));

        // New handles work, and the old one wrote nothing.
        assert_eq!(contents(&vfs, &path).unwrap(), b"x");
        let mut writer = vfs.open_append(&path).unwrap();
        writer.append(b"y").unwrap();
        assert_eq!(contents(&vfs, &path).unwrap(), b"xy");
    }

    #[test]
    fn a_crash_releases_locks() {
        for profile in PROFILES {
            let vfs = fault_vfs(profile);
            let path = db("LOCK");
            let lock = vfs.lock_exclusive(&path).unwrap();
            assert_eq!(lock.path(), path);
            let locked = VfsErrorKind::Locked;
            assert_fails(
                vfs.lock_exclusive(&path),
                OpKind::LockExclusive,
                &path,
                locked,
            );

            vfs.crash(Tear::DropAll).unwrap();
            // Under `Unix`, the lock file's name was never made durable.
            let survived = listed(&vfs, "db") == ["LOCK"];
            assert_eq!(survived, profile == DirProfile::Ntfs);
            let again = vfs.lock_exclusive(&path).unwrap();
            // The old lock is released already, so dropping it changes
            // nothing.
            drop(lock);
            assert_fails(
                vfs.lock_exclusive(&path),
                OpKind::LockExclusive,
                &path,
                locked,
            );
            drop(again);
            drop(vfs.lock_exclusive(&path).unwrap());
        }
    }

    #[test]
    fn files_already_in_the_wrapped_vfs_are_durable() {
        let mem = MemVfs::new();
        mem.create_dir_all(Path::new("db")).unwrap();
        for name in ["a", "b", "c", "LOCK"] {
            write_durable(&mem, &db(name), name.as_bytes());
        }
        let vfs = FaultVfs::new(mem, DirProfile::Unix);
        vfs.remove(&db("a")).unwrap();
        let mut b = vfs.open_append(&db("b")).unwrap();
        b.append(b" and more").unwrap();
        let mut c = vfs.create_new(&db("c.tmp")).unwrap();
        c.append(b"replaced").unwrap();
        c.sync_data().unwrap();
        vfs.fail_at(OpKind::SyncDir, 1, io::ErrorKind::Other);
        vfs.rename_durable(&db("c.tmp"), &db("c")).unwrap_err();
        let _lock = vfs.lock_exclusive(&db("LOCK")).unwrap();

        vfs.crash(Tear::DropAll).unwrap();
        assert_eq!(listed(&vfs, "db"), ["LOCK", "a", "b", "c"]);
        for name in ["a", "b", "c", "LOCK"] {
            assert_eq!(contents(&vfs, &db(name)).unwrap(), name.as_bytes());
        }
    }

    #[test]
    fn op_count_counts_every_operation() {
        let vfs = FaultVfs::new(MemVfs::new(), DirProfile::Unix);
        assert_eq!(vfs.op_count(), 0);
        vfs.create_dir_all(Path::new("db/tmp")).unwrap();
        let mut file = vfs.create_new(Path::new("db/tmp/a")).unwrap();
        file.append(b"x").unwrap();
        file.sync_data().unwrap();
        assert_eq!((file.len(), file.is_empty()), (1, false));
        assert_eq!(vfs.op_count(), 4);
        // A rename within one directory syncs it once, and one between two
        // directories syncs both.
        vfs.rename_durable(Path::new("db/tmp/a"), Path::new("db/tmp/b"))
            .unwrap();
        assert_eq!(vfs.op_count(), 6);
        vfs.rename_durable(Path::new("db/tmp/b"), &db("b")).unwrap();
        assert_eq!(vfs.op_count(), 9);
        // Failed operations count, and a crash doesn't.
        vfs.file_size(&db("missing")).unwrap_err();
        vfs.crash(Tear::DropAll).unwrap();
        assert_eq!(vfs.op_count(), 10);
        let reader = vfs.open_read(&db("b")).unwrap();
        reader.read_exact_at(0, &mut [0; 1]).unwrap();
        assert_eq!((reader.len(), vfs.op_count()), (1, 12));
    }

    /// How long a test waits for another thread before it fails.
    const WAIT: Duration = Duration::from_secs(10);

    /// Syncs `file` on a new thread, and returns a receiver of the result.
    fn sync_on_a_thread(
        mut file: Box<dyn WritableFile>,
    ) -> std::sync::mpsc::Receiver<Result<(), VfsError>> {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(file.sync_data()));
        receiver
    }

    #[test]
    fn a_held_sync_waits_until_released_while_other_operations_go_on() {
        let vfs = fault_vfs(DirProfile::Unix);
        let path = db("a");
        let mut file = vfs.create_new(&path).unwrap();
        vfs.sync_dir(Path::new("db")).unwrap();
        file.append(b"one;").unwrap();

        let hold = vfs.hold_sync(1);
        assert_eq!(format!("{hold:?}"), "SyncHold { state: Armed }");
        let synced = sync_on_a_thread(file);
        assert!(hold.wait_reached(WAIT));
        assert_eq!(format!("{hold:?}"), "SyncHold { state: Reached }");
        assert!(synced.try_recv().is_err(), "the held sync returned");
        // The lock is free: a second handle appends to the same file.
        let mut second = vfs.open_append(&path).unwrap();
        second.append(b"two;").unwrap();
        assert_eq!(vfs.file_size(&path).unwrap(), 8);
        // The held sync counted when it was made: `create_dir_all`,
        // `create_new`, `sync_dir`, `append`, the sync, `open_append`,
        // `append`, and `file_size`.
        assert_eq!(vfs.op_count(), 8);

        hold.release();
        synced.recv_timeout(WAIT).unwrap().unwrap();
        // It started after both appends, so it made both durable.
        vfs.crash(Tear::DropAll).unwrap();
        assert_eq!(contents(&vfs, &path).unwrap(), b"one;two;");
    }

    #[test]
    fn a_held_sync_fails_after_release_when_scheduled_or_crashed() {
        let vfs = fault_vfs(DirProfile::Unix);
        let path = db("a");
        let full = VfsErrorKind::Io(io::ErrorKind::StorageFull);

        let mut file = vfs.create_new(&path).unwrap();
        vfs.sync_dir(Path::new("db")).unwrap();
        file.append(b"x").unwrap();
        vfs.fail_at(OpKind::SyncData, 1, io::ErrorKind::StorageFull);
        let hold = vfs.hold_sync(1);
        let synced = sync_on_a_thread(file);
        assert!(hold.wait_reached(WAIT));
        hold.release();
        assert_fails(
            synced.recv_timeout(WAIT).unwrap(),
            OpKind::SyncData,
            &path,
            full,
        );

        // A crash while the sync waits makes it fail as a stale handle.
        let mut file = vfs.open_append(&path).unwrap();
        file.append(b"y").unwrap();
        let hold = vfs.hold_sync(1);
        let synced = sync_on_a_thread(file);
        assert!(hold.wait_reached(WAIT));
        vfs.crash(Tear::DropAll).unwrap();
        drop(hold);
        assert_fails(
            synced.recv_timeout(WAIT).unwrap(),
            OpKind::SyncData,
            &path,
            STALE,
        );
        // Neither sync made `x` or `y` durable.
        assert_eq!(contents(&vfs, &path).unwrap(), b"");
    }

    #[test]
    fn a_hold_counts_syncs_from_the_next_one_across_files() {
        let vfs = fault_vfs(DirProfile::Unix);
        let mut a = vfs.create_new(&db("a")).unwrap();
        let b = vfs.create_new(&db("b")).unwrap();

        let hold = vfs.hold_sync(2);
        // A sync of `dir` isn't a `sync_data`, and doesn't count.
        vfs.sync_dir(Path::new("db")).unwrap();
        a.sync_data().unwrap();
        assert!(!hold.wait_reached(Duration::ZERO));
        let synced = sync_on_a_thread(b);
        assert!(hold.wait_reached(WAIT));
        hold.release();
        synced.recv_timeout(WAIT).unwrap().unwrap();

        // Two holds due on one sync hold it until the first is released.
        let first = vfs.hold_sync(1);
        let second = vfs.hold_sync(1);
        let synced = sync_on_a_thread(a);
        assert!(first.wait_reached(WAIT));
        assert!(!second.wait_reached(Duration::ZERO));
        first.release();
        synced.recv_timeout(WAIT).unwrap().unwrap();

        // A hold released before its sync is made doesn't hold it.
        vfs.hold_sync(1).release();
        let synced = sync_on_a_thread(vfs.open_append(&db("a")).unwrap());
        synced.recv_timeout(WAIT).unwrap().unwrap();
        drop(second);
    }

    #[test]
    #[should_panic(expected = "`nth` counts from 1, the next sync")]
    fn hold_sync_refuses_zero() {
        let _hold = fault_vfs(DirProfile::Unix).hold_sync(0);
    }

    #[test]
    fn a_sync_through_any_handle_makes_the_whole_file_durable() {
        for profile in PROFILES {
            let vfs = fault_vfs(profile);
            let path = db("a");
            let mut writer = vfs.create_new(&path).unwrap();
            vfs.sync_dir(Path::new("db")).unwrap();
            let mut syncer = vfs.open_append(&path).unwrap();
            writer.append(b"appended through the first handle").unwrap();
            syncer.sync_data().unwrap();
            writer.append(b"; not synced").unwrap();
            vfs.crash(Tear::DropAll).unwrap();
            assert_eq!(
                contents(&vfs, &path).unwrap(),
                b"appended through the first handle"
            );
        }
    }

    #[test]
    fn debug_shows_no_contents() {
        let vfs = fault_vfs(DirProfile::Unix);
        write_durable(&vfs, &db("secret"), b"user data");
        assert_eq!(format!("{vfs:?}"), "FaultVfs { profile: Unix, .. }");
    }

    #[test]
    fn keys_drop_dot_components() {
        assert_eq!(key(Path::new("./db/./a")), Path::new("db/a"));
        assert_eq!(key(Path::new("db/")), Path::new("db"));
        assert_eq!(key(Path::new(".")), Path::new(""));
        assert_eq!(key(Path::new("/db/a")), Path::new("/db/a"));
    }

    /// One step of the model test, over the files `db/0` to `db/3`.
    #[derive(Debug)]
    enum Step {
        Create(u8),
        Append(u8, Vec<u8>),
        Sync(u8),
        SyncDir,
        Remove(u8),
        Rename(u8, u8),
        Crash(Tear),
    }

    fn pick_file(rng: &mut Pcg32) -> u8 {
        u8::try_from(rng.range(0..4)).expect("below 4")
    }

    fn generate_steps(rng: &mut Pcg32, size: u32) -> (DirProfile, Vec<Step>) {
        let file = pick_file;
        let profile = if rng.range(0..2) == 0 {
            DirProfile::Unix
        } else {
            DirProfile::Ntfs
        };
        let steps = (0..size)
            .map(|_| match rng.range(0..8) {
                0 => Step::Create(file(rng)),
                1 | 2 => {
                    let len = rng.range(0..7);
                    let bytes = (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect();
                    Step::Append(file(rng), bytes)
                }
                3 => Step::Sync(file(rng)),
                4 => Step::SyncDir,
                5 => Step::Remove(file(rng)),
                6 => Step::Rename(file(rng), file(rng)),
                _ => Step::Crash(match rng.range(0..5) {
                    0 => Tear::DropAll,
                    align => Tear::KeepAlignedPrefix {
                        align: u32::try_from(align).expect("below 5"),
                    },
                }),
            })
            .collect();
        (profile, steps)
    }

    fn path(file: u8) -> PathBuf {
        db(&file.to_string())
    }

    /// One file of the model: its bytes, how many are synced, and where
    /// the last unsynced write starts.
    #[derive(Default)]
    struct ModelFile {
        data: Vec<u8>,
        synced: usize,
        last: Option<usize>,
    }

    /// What `FaultVfs` should do, worked out on its own: files by number,
    /// and the names that lead to them now and after a crash.
    struct Model {
        profile: DirProfile,
        files: Vec<ModelFile>,
        live: BTreeMap<u8, usize>,
        durable: BTreeMap<u8, usize>,
    }

    impl Model {
        fn file(&mut self, name: u8) -> Result<&mut ModelFile, VfsErrorKind> {
            let id = *self.live.get(&name).ok_or(NOT_FOUND)?;
            Ok(&mut self.files[id])
        }

        fn apply(&mut self, step: &Step) -> Result<(), VfsErrorKind> {
            let ntfs = self.profile == DirProfile::Ntfs;
            match step {
                Step::Create(name) => {
                    if self.live.contains_key(name) {
                        return Err(VfsErrorKind::Io(io::ErrorKind::AlreadyExists));
                    }
                    self.files.push(ModelFile::default());
                    let id = self.files.len() - 1;
                    self.live.insert(*name, id);
                    if ntfs {
                        self.durable.insert(*name, id);
                    }
                }
                Step::Append(name, bytes) => {
                    let file = self.file(*name)?;
                    if !bytes.is_empty() {
                        file.last = Some(file.data.len());
                        file.data.extend_from_slice(bytes);
                    }
                }
                Step::Sync(name) => {
                    let file = self.file(*name)?;
                    file.synced = file.data.len();
                    file.last = None;
                }
                Step::SyncDir => self.durable = self.live.clone(),
                Step::Remove(name) => {
                    self.live.remove(name).ok_or(NOT_FOUND)?;
                    if ntfs {
                        self.durable.remove(name);
                    }
                }
                Step::Rename(from, to) => {
                    let id = self.live.remove(from).ok_or(NOT_FOUND)?;
                    self.live.insert(*to, id);
                    // The rename syncs the directory, which makes every
                    // change in it durable.
                    self.durable = self.live.clone();
                }
                Step::Crash(tear) => {
                    self.live = self.durable.clone();
                    for id in self.live.values() {
                        let file = &mut self.files[*id];
                        let keep = match (tear, file.last) {
                            (Tear::KeepAlignedPrefix { align }, Some(start)) => {
                                let align = usize::try_from(*align).unwrap();
                                (file.data.len() / align * align).max(start)
                            }
                            _ => file.synced,
                        };
                        file.data.truncate(keep);
                        file.synced = keep;
                        file.last = None;
                    }
                }
            }
            Ok(())
        }
    }

    fn run(vfs: &FaultVfs, step: &Step) -> Result<(), VfsErrorKind> {
        let result = match step {
            Step::Create(name) => vfs.create_new(&path(*name)).map(drop),
            Step::Append(name, bytes) => vfs
                .open_append(&path(*name))
                .and_then(|mut file| file.append(bytes)),
            Step::Sync(name) => vfs
                .open_append(&path(*name))
                .and_then(|mut file| file.sync_data()),
            Step::SyncDir => vfs.sync_dir(Path::new("db")),
            Step::Remove(name) => vfs.remove(&path(*name)),
            Step::Rename(from, to) => vfs.rename_durable(&path(*from), &path(*to)),
            Step::Crash(tear) => vfs.crash(*tear),
        };
        result.map_err(|error| error.kind())
    }

    /// Runs `steps` on a `FaultVfs` and on the model, and checks that every
    /// result, listing, and file agrees.
    fn steps_match_the_model(case: &(DirProfile, Vec<Step>)) -> Result<(), String> {
        let (profile, steps) = case;
        let vfs = fault_vfs(*profile);
        let mut model = Model {
            profile: *profile,
            files: Vec::new(),
            live: BTreeMap::new(),
            durable: BTreeMap::new(),
        };
        for (n, step) in steps.iter().enumerate() {
            let got = run(&vfs, step);
            let want = model.apply(step);
            if got != want {
                return Err(format!("step {n}, {step:?}: got {got:?}, want {want:?}"));
            }
            let names: Vec<String> = model.live.keys().map(ToString::to_string).collect();
            if listed(&vfs, "db") != names {
                return Err(format!(
                    "after step {n}: listed {:?}, want {names:?}",
                    listed(&vfs, "db")
                ));
            }
            for (name, id) in &model.live {
                let data = contents(&vfs, &path(*name));
                if data.as_ref() != Some(&model.files[*id].data) {
                    return Err(format!(
                        "after step {n}: file {name} holds {data:?}, want {:?}",
                        model.files[*id].data
                    ));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn random_steps_match_a_model() {
        check_sized(
            "fault_vfs_matches_a_model",
            300,
            generate_steps,
            steps_match_the_model,
        );
    }
}
