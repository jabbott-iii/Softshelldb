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
//! commit write batches, and take snapshots.
//!
//! Today it has the write half. [`Storage::open`] creates a new database
//! only; reopening one, with its `IDENTITY`, `LOCK`, manifest, and
//! recovery, comes with roadmap task M3.5, and reads and iterators with
//! M3.6.

use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::path::Path;
use std::sync::Arc;

use softshell_core::clock::SystemClock;
use softshell_core::error::Chain;
use softshell_core::id::{Id, IdGenerator};
use softshell_core::limits::Limits;
use softshell_core::log;
use softshell_core::rng::Pcg32;
use softshell_platform::vfs::Vfs;

use crate::batch::WriteBatch;
use crate::commit::{CommitTicket, Shared, SyncPolicy};
use crate::error::StorageError;
use crate::key::Sequence;
use crate::wal::{SegmentHeader, SegmentWriter};

/// How a [`Storage`] is opened.
///
/// Make one with [`StorageOptions::default`] and set the fields that need
/// another value. Later roadmap tasks add fields, so new ones may come in
/// any release.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct StorageOptions {
    /// The limits every key and value must fit. A commit with a longer key
    /// or value is refused, because replay, which reads the WAL under these
    /// limits, would refuse it. Default: [`Limits::default`].
    pub limits: Limits,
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

/// An open database: the storage engine's write path, group commit, and
/// snapshots.
///
/// A `Storage` is [`Send`] and [`Sync`]: threads share one through an
/// `Arc`, and any of them may commit. Commits are numbered in the order
/// their appends take the commit queue's lock.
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
    /// Whether [`close`](Self::close) has run, so dropping does nothing.
    closed: bool,
}

impl Storage {
    /// Creates a new database in `dir`, through `vfs`.
    ///
    /// It creates `dir` and its parents if they are missing, gives the
    /// database a random ID, and starts WAL segment 1, `000001.wal`. Until
    /// roadmap task M3.5, the ID is kept in memory only, and an existing
    /// database can't be opened.
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when `dir` can't be created, or the segment
    /// can't be created because it already exists or the OS refuses.
    pub fn open(
        vfs: Arc<dyn Vfs>,
        dir: &Path,
        options: StorageOptions,
    ) -> Result<Self, StorageError> {
        vfs.create_dir_all(dir).map_err(StorageError::Io)?;
        let header = SegmentHeader {
            database: random_id(),
            number: 1,
        };
        let wal = SegmentWriter::create(&*vfs, dir, header)?;
        // A second handle on the segment syncs it, so appends through the
        // first go on during a sync.
        let sync_file = vfs.open_append(wal.path()).map_err(StorageError::Io)?;
        Ok(Self {
            shared: Arc::new(Shared::new(wal, sync_file, options.limits)),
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
    /// - [`StorageError::Halted`] when an earlier write or sync failed.
    /// - [`StorageError::Io`] when the WAL write fails. Writes are then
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

    /// Stops the WAL syncer thread, then syncs the WAL, so every commit
    /// appended so far is durable, under every policy.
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
        self.shared.stop_syncer();
        self.shared.sync_all()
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

/// A random database ID. Its random bits come from a [`Pcg32`] seeded by
/// the standard library's [`RandomState`], whose keys the standard library
/// seeds from the OS on every target. `OsEntropy` would be the usual
/// source, but it is built on Linux only until roadmap tasks M1.3 and M1.4.
/// The ID needs to be unlikely to collide, not secret.
fn random_id() -> Id {
    let seed = |n: u64| RandomState::new().hash_one(n);
    let entropy = Pcg32::new(seed(0), seed(1));
    IdGenerator::new(SystemClock, entropy)
        .next_id()
        .expect("a `Pcg32` never fails as an `Entropy` source")
}
