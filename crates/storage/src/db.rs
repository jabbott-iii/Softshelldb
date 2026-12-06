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

//! [`Storage`], the storage engine as its callers use it: open a database,
//! commit write batches, flush, and take snapshots.
//!
//! Today it has the write half: [`Storage::open`] creates a database or
//! recovers one, and commits go to the WAL and the memtable, which a flush
//! thread writes to SST files once full. Reads and iterators come with
//! roadmap task M3.6.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use softshell_core::error::Chain;
use softshell_core::limits::Limits;
use softshell_core::log;
use softshell_platform::error::VfsErrorKind;
use softshell_platform::vfs::{FileLock, Vfs};

use crate::batch::WriteBatch;
use crate::commit::{CommitTicket, Shared, SyncPolicy};
use crate::error::StorageError;
use crate::key::Sequence;
use crate::manifest::ROTATE_BYTES;
use crate::recovery::recover;
use crate::tree::Tree;

/// The file in the database directory that an open [`Storage`] holds an
/// exclusive lock on. It holds no data.
pub const LOCK_FILE: &str = "LOCK";

/// How a [`Storage`] is opened.
///
/// Make one with [`StorageOptions::default`] and set the fields that need
/// another value. Later roadmap tasks add fields, so new ones may come in
/// any release.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct StorageOptions {
    /// The limits every key and value must fit. A commit with a longer key
    /// or value is refused, because replay, which reads the WAL under these
    /// limits, would refuse it. Open a database with limits at least as
    /// large as those it was written with. Default: [`Limits::default`].
    pub limits: Limits,
    /// The size the active memtable's data reaches before the next commit
    /// switches to a new memtable and WAL segment, and the full one is
    /// flushed to an SST file. It counts every key and value the memtable
    /// holds ([`MemTable::data_bytes`](crate::memtable::MemTable::data_bytes)).
    /// 0 switches before every commit. Default: 64 MiB.
    pub memtable_bytes: usize,
}

impl Default for StorageOptions {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            memtable_bytes: 64 * 1024 * 1024,
        }
    }
}

/// A view of the database at one sequence number: every commit up to it,
/// and none after.
///
/// [`Storage::snapshot`] gives the visible state, and
/// [`Storage::writer_view`] the last appended one. Reads at a snapshot come
/// with roadmap task M3.6.
#[derive(Clone, Debug)]
pub struct Snapshot {
    sequence: Sequence,
}

impl Snapshot {
    /// The sequence number of the last operation the snapshot includes, or
    /// [`Sequence::ZERO`] before the first commit.
    #[must_use]
    pub const fn sequence(&self) -> Sequence {
        self.sequence
    }
}

/// An open database: the storage engine's write path, group commit,
/// flushes, and snapshots.
///
/// A `Storage` is [`Send`] and [`Sync`]: threads share one through an
/// `Arc`, and any of them may commit. Commits are numbered in the order
/// their appends take the commit queue's lock. While it is open, it holds
/// an exclusive lock on the directory's [`LOCK_FILE`], so no other
/// `Storage`, in this process or another, opens the same database.
///
/// ```
/// use std::path::Path;
/// use std::sync::Arc;
///
/// use softshell_core::limits::Limits;
/// use softshell_platform::mem::MemVfs;
/// use softshell_storage::batch::WriteBatch;
/// use softshell_storage::commit::SyncPolicy;
/// use softshell_storage::db::{Storage, StorageOptions};
///
/// let storage = Storage::open(Arc::new(MemVfs::new()), Path::new("db"), StorageOptions::default())?;
/// let mut batch = WriteBatch::new(1 << 20, &Limits::default());
/// batch.put(b"tide", b"high")?;
/// batch.delete(b"moon")?;
///
/// // `write` returns once the commit is synced, and it is then visible.
/// let last = storage.write(batch, SyncPolicy::Always)?;
/// assert_eq!(last.get(), 2);
/// assert_eq!(storage.snapshot().sequence(), last);
/// storage.close()?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Storage {
    shared: Arc<Shared>,
    /// The lock on [`LOCK_FILE`], released once the storage is closed.
    lock: Option<FileLock>,
    /// Whether [`close`](Self::close) has run, so dropping does nothing.
    closed: bool,
}

impl Storage {
    /// Opens the database in `dir`, through `vfs`, or creates one if `dir`
    /// holds none, and starts the flush thread.
    ///
    /// It creates `dir` and its parents if they are missing, and locks
    /// [`LOCK_FILE`] in it. A new database gets a random ID, kept in its
    /// `IDENTITY` file. An existing one is recovered: the manifest that
    /// `CURRENT` names gives its SST files, and every WAL segment it still
    /// needs is replayed and flushed to a level-0 SST file, so every commit
    /// that was durable before a close or a crash is there again. A torn
    /// tail at the end of the newest segment, which a crash leaves, is
    /// dropped and logged at `warn`. Open then writes a new manifest,
    /// starts a new WAL segment, and deletes every file the database no
    /// longer needs, `tmp/` included, logging each at `info`.
    ///
    /// # Errors
    ///
    /// - [`StorageError::Locked`] when another `Storage` holds the lock.
    /// - [`StorageError::Corruption`] when a file it reads is damaged or
    ///   missing, or belongs to another database: `CURRENT` missing in a
    ///   directory with WAL segments or SST files, `IDENTITY`, the
    ///   manifest, or a listed SST file missing, or a WAL segment or the
    ///   manifest damaged anywhere but in a torn tail.
    /// - [`StorageError::Limit`] when the manifest or the WAL holds a key
    ///   or value longer than [`StorageOptions::limits`] allows, or the
    ///   manifest is larger than
    ///   [`MAX_MANIFEST_BYTES`](crate::manifest::MAX_MANIFEST_BYTES).
    /// - [`StorageError::Io`] when a file can't be read, written, synced,
    ///   or deleted.
    /// - [`StorageError::Thread`] when the flush thread can't start.
    pub fn open(
        vfs: Arc<dyn Vfs>,
        dir: &Path,
        options: StorageOptions,
    ) -> Result<Self, StorageError> {
        vfs.create_dir_all(dir).map_err(StorageError::Io)?;
        let lock = vfs
            .lock_exclusive(&dir.join(LOCK_FILE))
            .map_err(|err| match err.kind() {
                VfsErrorKind::Locked => StorageError::Locked(err),
                _ => StorageError::Io(err),
            })?;
        let recovered = recover(&*vfs, dir, &options.limits)?;
        // A second handle on the segment syncs it, so appends through the
        // first go on during a sync.
        let sync_file = vfs
            .open_append(recovered.wal.path())
            .map_err(StorageError::Io)?;
        let tree = Tree::new(
            Arc::clone(&vfs),
            dir,
            recovered.database,
            options.limits,
            recovered.versions,
            recovered.manifest,
            recovered.wal.number(),
            ROTATE_BYTES,
        );
        let shared = Arc::new(Shared::new(
            tree,
            recovered.wal,
            sync_file,
            recovered.last,
            options.limits,
            options.memtable_bytes,
        ));
        shared.start_flusher()?;
        Ok(Self {
            shared,
            lock: Some(lock),
            closed: false,
        })
    }

    /// Commits `batch` under `sync`, and returns once its batch is in the
    /// WAL and the memtable, before it is durable: wait on the returned
    /// ticket for that.
    ///
    /// Its operations take the next sequence numbers, in order, and it is
    /// in the [`writer_view`](Self::writer_view) at once. The
    /// [`snapshot`](Self::snapshot) includes it only once it and every
    /// commit before it are durable as their [`SyncPolicy`] says.
    ///
    /// The first [`SyncPolicy::Interval`] commit starts the WAL syncer
    /// thread, which runs until the storage is closed.
    ///
    /// When the active memtable's data has reached
    /// [`StorageOptions::memtable_bytes`], the commit first switches to a
    /// new memtable and WAL segment: it syncs the old segment, creates the
    /// new one, and queues the full memtable for the flush thread. Nothing
    /// slows commits while memtables wait for it until roadmap task M4.2
    /// adds backpressure.
    ///
    /// # Errors
    ///
    /// Nothing is written after any of these but the last two:
    ///
    /// - [`InvalidInput::EmptyBatch`](crate::error::InvalidInput::EmptyBatch)
    ///   for a batch with no operations.
    /// - [`InvalidInput::ZeroInterval`](crate::error::InvalidInput::ZeroInterval)
    ///   for an `Interval` of zero.
    /// - [`StorageError::Limit`] for a key or value longer than
    ///   [`StorageOptions::limits`] allows.
    /// - [`StorageError::Thread`] when the syncer thread can't start.
    /// - [`StorageError::Halted`] when an earlier write, sync, or flush
    ///   failed.
    /// - [`StorageError::Io`] when the WAL write fails, or a switch fails
    ///   to sync the old segment or create the new one. Writes are then
    ///   halted, and later ones return `Halted`.
    pub fn append(
        &self,
        batch: WriteBatch,
        sync: SyncPolicy,
    ) -> Result<CommitTicket, StorageError> {
        self.shared.append(&batch, sync)
    }

    /// [`append`](Self::append) followed by [`CommitTicket::wait`]: returns
    /// the commit's last sequence number once the commit is durable and
    /// visible.
    ///
    /// # Errors
    ///
    /// Those of `append` and `wait`.
    pub fn write(&self, batch: WriteBatch, sync: SyncPolicy) -> Result<Sequence, StorageError> {
        self.append(batch, sync)?.wait()
    }

    /// Flushes every commit appended so far to SST files: switches to a
    /// new memtable and WAL segment, if the active memtable holds anything,
    /// then waits until the flush thread has written every memtable
    /// switched out so far to a level-0 SST file, recorded it in the
    /// manifest, and deleted the WAL segments it made obsolete.
    ///
    /// # Errors
    ///
    /// - [`StorageError::Halted`] when an earlier write, sync, or flush
    ///   failed, or the flush thread stopped with memtables left.
    /// - [`StorageError::Io`] when the switch fails, or when the flush
    ///   thread stopped on an I/O error that no earlier call returned:
    ///   writing or syncing an SST file, the manifest, or `CURRENT`.
    ///   Writes are then halted.
    /// - [`StorageError::Limit`] when a version in the memtable makes an
    ///   SST block larger than [`Limits::max_decompressed_bytes`] allows.
    pub fn flush(&self) -> Result<(), StorageError> {
        self.shared.flush()
    }

    /// The visible state: every commit that has reached its durability
    /// point, with every commit before it.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            sequence: self.shared.visible(),
        }
    }

    /// The last appended state, which may not be durable yet. Only the
    /// single writer uses it, to read its own earlier commits while they
    /// wait for their sync.
    #[must_use]
    pub fn writer_view(&self) -> Snapshot {
        Snapshot {
            sequence: self.shared.appended(),
        }
    }

    /// Stops the flush thread, once it finishes the flush it is running,
    /// and the WAL syncer thread, then syncs the WAL, so every commit
    /// appended so far is durable, under every policy, and releases the
    /// lock. Memtables left unflushed are in the WAL, and the next open
    /// flushes them.
    ///
    /// Dropping a `Storage` does the same, and logs an error it can't
    /// return. Tickets still waiting are served by the final sync.
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when the final sync fails, and
    /// [`StorageError::Halted`] when writes were halted, so commits since
    /// the last successful sync may not be durable.
    pub fn close(mut self) -> Result<(), StorageError> {
        self.shut_down()
    }

    /// What `close` and `drop` do, once.
    fn shut_down(&mut self) -> Result<(), StorageError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.shared.stop_flusher();
        self.shared.stop_syncer();
        let result = self.shared.sync_all();
        // Released only after the final sync, so no other open replays the
        // WAL while it may still change.
        drop(self.lock.take());
        result
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        if let Err(error) = self.shut_down() {
            log::error!("closing the storage engine failed: {}", Chain::new(&error));
        }
    }
}

impl fmt::Debug for Storage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Storage")
            .field("visible", &self.shared.visible())
            .field("appended", &self.shared.appended())
            .finish_non_exhaustive()
    }
}
