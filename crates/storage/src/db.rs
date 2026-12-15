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
//! commit write batches, flush, compact, take snapshots, and read at them.
//!
//! [`Storage::open`] creates a database or recovers one, and commits go to
//! the WAL and the memtable, which a flush thread writes to SST files once
//! full. Compaction threads merge those files down the levels. A
//! [`Snapshot`] pins the memtables and files that hold every commit up to
//! its sequence number, and [`Storage::get`] and [`Storage::iter`] read at
//! it.

use std::fmt;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use softshell_core::error::Chain;
use softshell_core::limits::Limits;
use softshell_core::log;
use softshell_platform::error::VfsErrorKind;
use softshell_platform::vfs::{FileLock, Vfs};

use crate::batch::WriteBatch;
use crate::cache::Caches;
use crate::check::CheckReport;
use crate::commit::{CommitTicket, Shared, SyncPolicy};
use crate::compaction::{BackgroundMode, Settings};
use crate::error::StorageError;
use crate::iter::{self, Direction, KeyRange, StorageIter};
use crate::key::Sequence;
use crate::manifest::ROTATE_BYTES;
use crate::memtable::MemTable;
use crate::recovery::recover;
use crate::tree::{Registration, Tree};
use crate::version::{LEVELS, Version};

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
    /// The number of full memtables that may wait for the flush thread.
    /// Once that many wait, a commit that must switch to a new memtable
    /// first waits until one is flushed, so at most this many full
    /// memtables and the active one are in memory.
    /// [`flush`](Storage::flush) switches without waiting, because it then
    /// waits for every flush itself. Applies under
    /// [`BackgroundMode::Threads`] only. Default: 2.
    pub max_immutable_memtables: NonZeroUsize,
    /// The bytes of data blocks the block cache keeps, already checked and
    /// decompressed, so a read that needs one again doesn't read the file.
    /// The cache has 16 shards, which each keep an equal share, and a
    /// block larger than its shard's share isn't kept, so the cache never
    /// holds more than this. Each block is charged the size of its
    /// contents. 0 turns the cache off. Default: 64 MiB.
    pub block_cache_bytes: usize,
    /// The size at which a compaction starts a new file: once the file it
    /// writes holds this many bytes of finished data blocks, the next user
    /// key goes to a new file. One key's versions never span two files of
    /// a level, so a file can grow past it. Default: 64 MiB.
    pub target_file_bytes: u64,
    /// The bytes of files level 1 may hold before it is compacted into
    /// level 2. Each level below may hold
    /// [`LEVEL_MULTIPLIER`](crate::compaction::LEVEL_MULTIPLIER) times
    /// more, and level 6, the last, any amount. Default: 256 MiB.
    pub l1_target_bytes: NonZeroU64,
    /// The number of level-0 files at which level 0 is compacted into
    /// level 1. Default: 4.
    pub l0_compaction_trigger: NonZeroUsize,
    /// The number of level-0 files at which each commit waits 1 ms before
    /// it writes anything, so compaction can catch up. A value below
    /// [`l0_compaction_trigger`](Self::l0_compaction_trigger) acts as the
    /// trigger, because no compaction runs below it. Applies under
    /// [`BackgroundMode::Threads`] only. Default: 8.
    pub l0_slowdown: NonZeroUsize,
    /// The number of level-0 files at which commits wait, before they write
    /// anything, until compaction brings the count below it. A value below
    /// [`l0_compaction_trigger`](Self::l0_compaction_trigger) acts as the
    /// trigger, because no compaction runs below it, so the wait would
    /// never end. Applies under [`BackgroundMode::Threads`] only.
    /// Default: 12.
    pub l0_stop: NonZeroUsize,
    /// How long a commit may wait for compaction at
    /// [`l0_stop`](Self::l0_stop), or for a flush at
    /// [`max_immutable_memtables`](Self::max_immutable_memtables), before it
    /// gives up with [`StorageError::Stalled`]. The time counts from the
    /// call to [`append`](Storage::append). `None` waits as long as it
    /// takes. Default: `None`.
    pub stall_timeout: Option<Duration>,
    /// The number of compaction threads under
    /// [`BackgroundMode::Threads`]. Default: half the CPU cores that
    /// [`std::thread::available_parallelism`] reports, at least 1 and at
    /// most 4.
    pub compaction_threads: NonZeroUsize,
    /// Where flushes and compactions run. Default:
    /// [`BackgroundMode::Threads`].
    pub background: BackgroundMode,
    /// The most SST files the table cache keeps open, each with its index
    /// and filter blocks in memory, so a read doesn't open a file again.
    /// Past it, the file unused for longest leaves the cache, and closes
    /// once no read is using it. Reads and compactions in progress may hold
    /// more files open. 0 turns the cache off, so each read opens each file
    /// it reaches. Default: 1,000.
    pub max_open_files: usize,
}

impl Default for StorageOptions {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        Self {
            limits: Limits::default(),
            memtable_bytes: 64 * 1024 * 1024,
            max_immutable_memtables: NonZeroUsize::new(2).unwrap_or(NonZeroUsize::MIN),
            block_cache_bytes: 64 * 1024 * 1024,
            target_file_bytes: 64 * 1024 * 1024,
            l1_target_bytes: NonZeroU64::new(256 * 1024 * 1024).unwrap_or(NonZeroU64::MIN),
            l0_compaction_trigger: NonZeroUsize::new(4).unwrap_or(NonZeroUsize::MIN),
            l0_slowdown: NonZeroUsize::new(8).unwrap_or(NonZeroUsize::MIN),
            l0_stop: NonZeroUsize::new(12).unwrap_or(NonZeroUsize::MIN),
            stall_timeout: None,
            compaction_threads: NonZeroUsize::new((cores / 2).clamp(1, 4))
                .unwrap_or(NonZeroUsize::MIN),
            background: BackgroundMode::Threads,
            max_open_files: 1000,
        }
    }
}

/// The number of buckets in [`StorageStats::commits_per_sync`].
pub const SYNC_BUCKETS: usize = 16;

/// What a [`Storage`] has done since it was opened, and the size of each
/// level now, as [`Storage::stats`] reports it.
///
/// Every counter starts at 0 when the database opens: the work of an
/// earlier open, and of recovery, isn't counted. Each counter is exact,
/// but they are read one at a time while the engine runs, so two of them
/// may be a moment apart. New fields may come in any release.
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
/// storage.write(batch, SyncPolicy::Always)?;
/// storage.flush()?;
///
/// let stats = storage.stats();
/// assert_eq!(stats.user_bytes, 8);
/// assert_eq!((stats.wal_syncs, stats.flushes), (1, 1));
/// assert_eq!(stats.levels[0].files, 1);
/// assert!(stats.write_amplification().is_some_and(|amp| amp > 1.0));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct StorageStats {
    /// Each level's files and the work compactions did on it, from level 0
    /// to level 6.
    pub levels: [LevelStats; LEVELS],
    /// The bytes of the keys and values commits wrote: each put's key and
    /// value, and each delete's key. Write amplification divides by it.
    pub user_bytes: u64,
    /// Commits that waited 1 ms because level 0 held
    /// [`StorageOptions::l0_slowdown`] files or more.
    pub slowed_commits: u64,
    /// Commits that stalled until compaction brought level 0 below
    /// [`StorageOptions::l0_stop`] files, counted when each stall starts.
    pub compaction_stalls: u64,
    /// Commits that stalled until the flush thread flushed a memtable,
    /// because [`StorageOptions::max_immutable_memtables`] were waiting for
    /// it, counted when each stall starts.
    pub flush_stalls: u64,
    /// The time commits spent slowed down or stalled, summed over the
    /// commits, each counted when it ends.
    pub stall_time: Duration,
    /// The WAL syncs that succeeded.
    pub wal_syncs: u64,
    /// How many commits each successful WAL sync made durable, as a
    /// histogram: bucket `i` counts the syncs that covered from `2^i` to
    /// `2^(i+1) − 1` commits, so bucket 0 counts the syncs of one commit,
    /// bucket 1 those of 2 or 3, and so on. The last bucket also counts
    /// every larger sync. Group commit shows as syncs in the higher
    /// buckets.
    pub commits_per_sync: [u64; SYNC_BUCKETS],
    /// The memtables flushed to level-0 files.
    pub flushes: u64,
    /// The time flushes took, from writing the file to installing it,
    /// summed.
    pub flush_time: Duration,
    /// The compactions that installed: merges and rewrites, and the
    /// compactions that delete files a compaction filter emptied, without
    /// reading them.
    pub compactions: u64,
    /// The time those compactions took, from reading their first file to
    /// installing their last, summed.
    pub compaction_time: Duration,
    /// Data block lookups of reads and compactions that the block cache
    /// served.
    pub block_cache_hits: u64,
    /// Data block lookups of reads and compactions that the block cache
    /// didn't serve. A [`StorageOptions::block_cache_bytes`] of 0 makes
    /// every lookup a miss.
    pub block_cache_misses: u64,
    /// The data blocks that reads and compactions read from SST files
    /// after a miss. [`check`](Storage::check), which reads every block of
    /// every file on its own, isn't counted.
    pub data_blocks_read: u64,
    /// Point reads that probed a file's bloom filter: one for each file a
    /// [`get`](Storage::get) searched.
    pub filter_probes: u64,
    /// Probes the filter passed for a file that then held no version of
    /// the key at or before the read's sequence number: the searches the
    /// filter could have saved.
    pub filter_false_positives: u64,
}

impl StorageStats {
    /// Write amplification: the bytes flushes and compactions wrote to SST
    /// files, over every level, divided by [`user_bytes`](Self::user_bytes).
    /// `None` before the first commit.
    #[must_use]
    pub fn write_amplification(&self) -> Option<f64> {
        let written: u64 = self.levels.iter().map(|level| level.bytes_written).sum();
        ratio(written, self.user_bytes)
    }

    /// Space amplification, estimated as the bytes of every level's files
    /// divided by the bytes of the deepest level that holds any. In a
    /// tree whose deepest level holds every key once, older versions and
    /// tombstones in the levels above make up the rest. `None` while no
    /// level holds a file.
    #[must_use]
    pub fn space_amplification(&self) -> Option<f64> {
        let total: u64 = self.levels.iter().map(|level| level.bytes).sum();
        let deepest = self.levels.iter().rev().find(|level| level.files > 0)?;
        ratio(total, deepest.bytes)
    }
}

/// `numerator / denominator`, or `None` when the denominator is 0.
fn ratio(numerator: u64, denominator: u64) -> Option<f64> {
    // No `From` converts a `u64` to an `f64`. `as` rounds a value past
    // 2^53 to the nearest `f64`, which moves the ratio by less than one
    // part in 2^52; smaller values convert exactly.
    (denominator > 0).then(|| numerator as f64 / denominator as f64)
}

/// One level's files now, and what flushes and compactions did to it since
/// the database opened, in [`StorageStats::levels`].
///
/// New fields may come in any release.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LevelStats {
    /// The files the level holds now.
    pub files: usize,
    /// Their size, in bytes.
    pub bytes: u64,
    /// The compactions that wrote new files into the level: merges from
    /// the level above, and rewrites of the level's own files.
    pub compactions: u64,
    /// The bytes of the level's files that compactions read and merged.
    pub bytes_read: u64,
    /// The bytes of the files that flushes, into level 0, and compactions
    /// wrote into the level.
    pub bytes_written: u64,
}

/// A view of the database at one sequence number: every commit up to it,
/// and none after.
///
/// [`Storage::snapshot`] gives the visible state, and
/// [`Storage::writer_view`] the last appended one. [`Storage::get`] and
/// [`Storage::iter`] read at a snapshot of the same storage.
///
/// A snapshot pins what holds its commits: the memtables, and the list of
/// live SST files, as they were when it was taken. So a flush or a
/// compaction after it never changes what it reads, and while it lives it
/// keeps those memtables in memory and those files on disk, and
/// compactions keep every version it can see. A clone pins the same ones.
/// Its `Debug` shows no byte of a key or a value, so it is safe to log.
#[derive(Clone)]
pub struct Snapshot {
    sequence: Sequence,
    /// The memtables, newest first: the active one, then the immutable
    /// ones waiting for the flush thread.
    memtables: Vec<MemTable>,
    /// The live SST files.
    version: Arc<Version>,
    /// The snapshot's entry in the list of live snapshots, which tells
    /// compactions which versions to keep.
    _registration: Arc<Registration>,
}

impl Snapshot {
    /// The sequence number of the last operation the snapshot includes, or
    /// [`Sequence::ZERO`] before the first commit.
    #[must_use]
    pub const fn sequence(&self) -> Sequence {
        self.sequence
    }

    /// The version the snapshot pins, for tests.
    #[cfg(test)]
    pub(crate) const fn version(&self) -> &Arc<Version> {
        &self.version
    }
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Snapshot")
            .field("sequence", &self.sequence)
            .field("memtables", &self.memtables.len())
            .field("files", &self.version.file_count())
            .finish()
    }
}

/// An open database: the storage engine's write path, group commit,
/// flushes, snapshots, and reads.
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
    /// holds none, and starts the flush thread and the compaction threads,
    /// unless [`StorageOptions::background`] is [`BackgroundMode::Inline`].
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
    ///   manifest, or a listed SST file missing, the WAL segment the
    ///   manifest's log number names missing beside a later one, or a WAL
    ///   segment or the manifest damaged anywhere but in a torn tail.
    /// - [`StorageError::Limit`] when the manifest or the WAL holds a key
    ///   or value longer than [`StorageOptions::limits`] allows, or the
    ///   manifest is larger than
    ///   [`MAX_MANIFEST_BYTES`](crate::manifest::MAX_MANIFEST_BYTES).
    /// - [`StorageError::Io`] when a file can't be read, written, synced,
    ///   or deleted.
    /// - [`StorageError::Thread`] when the flush thread or a compaction
    ///   thread can't start.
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
            Settings::from_options(&options),
            Caches::from_options(&options),
        );
        let shared = Arc::new(Shared::new(
            tree,
            recovered.wal,
            sync_file,
            recovered.last,
            &options,
        ));
        shared.start_background()?;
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
    /// new one, and queues the full memtable for the flush thread.
    ///
    /// Under [`BackgroundMode::Threads`], backpressure holds the commit
    /// back, before it writes anything, while the background threads fall
    /// behind. While level 0 holds [`StorageOptions::l0_stop`] files or
    /// more, it waits until compaction brings the count below that; while
    /// it then holds [`StorageOptions::l0_slowdown`] files or more, it
    /// waits 1 ms; and when it must switch memtables while
    /// [`StorageOptions::max_immutable_memtables`] already wait for the
    /// flush thread, it waits until one is flushed. It waits with the
    /// commit queue's lock held, so the commits after it wait too. Each
    /// stall's start and end are logged at `info`, and
    /// [`stats`](Self::stats) counts them.
    ///
    /// Under [`BackgroundMode::Inline`], nothing holds the commit back: it
    /// flushes every memtable queued, and runs every compaction that is
    /// due, before it returns.
    ///
    /// # Errors
    ///
    /// Nothing is written after any of these but the last three:
    ///
    /// - [`InvalidInput::EmptyBatch`](crate::error::InvalidInput::EmptyBatch)
    ///   for a batch with no operations.
    /// - [`InvalidInput::ZeroInterval`](crate::error::InvalidInput::ZeroInterval)
    ///   for an `Interval` of zero.
    /// - [`StorageError::Limit`] for a key or value longer than
    ///   [`StorageOptions::limits`] allows.
    /// - [`StorageError::Thread`] when the syncer thread can't start.
    /// - [`StorageError::Stalled`] when backpressure held the commit back
    ///   longer than [`StorageOptions::stall_timeout`].
    /// - [`StorageError::Halted`] when an earlier write, sync, flush, or
    ///   compaction failed, including while the commit waited.
    /// - [`StorageError::Io`] when the WAL write fails, or a switch fails
    ///   to sync the old segment or create the new one. Writes are then
    ///   halted, and later ones return `Halted`.
    /// - Under [`BackgroundMode::Inline`], the errors of
    ///   [`flush`](Self::flush) and [`compact_range`](Self::compact_range)
    ///   from the flushes and compactions after the commit. The commit is
    ///   then in the WAL and the memtable, and may already be visible, but
    ///   writes are halted.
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
    /// Under [`BackgroundMode::Inline`], it writes those files itself, then
    /// runs every compaction that is due.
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
    /// - Under [`BackgroundMode::Inline`], the errors of
    ///   [`compact_range`](Self::compact_range) from the compactions.
    pub fn flush(&self) -> Result<(), StorageError> {
        self.shared.flush()
    }

    /// Flushes every commit appended so far, then merges every SST file
    /// that may hold a key of `range` into one level: the deepest level
    /// that holds such a file, or level 1 when only level 0 does. It
    /// merges level 0 into level 1, then level 1 into level 2, and so on,
    /// each level's files in `range` in one compaction, on the caller's
    /// thread. Then it rewrites, one file per compaction, each file of
    /// that last level in `range` that the merges didn't write, so what a
    /// file at the deepest level no longer needs is dropped too. While no
    /// other commit or compaction runs, every key of `range` then has its
    /// versions in one file of one level. A file is merged whole, so keys
    /// outside `range` in the same file move too, or are rewritten.
    ///
    /// Each compaction drops what no reader can see any longer, as
    /// background compactions do: a version that a newer version of its
    /// key hides from every live snapshot, a tombstone that hides nothing
    /// older, and every version that a compaction filter makes dead. It
    /// waits for a background compaction that holds a file it needs.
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
    /// use softshell_storage::iter::KeyRange;
    ///
    /// let storage = Storage::open(Arc::new(MemVfs::new()), Path::new("db"), StorageOptions::default())?;
    /// let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    /// batch.put(b"tide", b"low")?;
    /// storage.write(batch, SyncPolicy::Always)?;
    /// let before = storage.snapshot();
    ///
    /// let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    /// batch.put(b"tide", b"high")?;
    /// storage.write(batch, SyncPolicy::Always)?;
    /// storage.compact_range(KeyRange::all())?;
    ///
    /// // The older snapshot still reads the version it saw.
    /// assert_eq!(storage.get(b"tide", &before)?, Some(b"low".to_vec()));
    /// assert_eq!(storage.get(b"tide", &storage.snapshot())?, Some(b"high".to_vec()));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// - Those of [`flush`](Self::flush).
    /// - [`StorageError::Io`], [`StorageError::Corruption`], and
    ///   [`StorageError::Limit`] from reading the files it merges, or
    ///   writing the new ones, the manifest, or `CURRENT`.
    /// - [`StorageError::Halted`] when writes halted before or during it.
    ///
    /// After any of these but the first, writes are halted, as after a
    /// failed flush.
    pub fn compact_range(&self, range: KeyRange) -> Result<(), StorageError> {
        self.shared.compact_range(&range)
    }

    /// Adds a compaction filter for `prefix`: the keys under it were
    /// dropped by the commit whose last sequence number is `dropped_at`,
    /// and no reader at that number or later reads them. It replaces the
    /// filter for `prefix`, if there was one.
    ///
    /// Once every live snapshot, and the visible state, is at `dropped_at`
    /// or later, compactions drop every version of a key under `prefix`
    /// older than `dropped_at`, and delete a file whose every key is under
    /// `prefix` and whose versions are all older, without reading it.
    /// Versions at `dropped_at` or later are kept. A snapshot taken
    /// earlier keeps reading the keys under `prefix` while it lives.
    ///
    /// Filters are kept in memory only: register them again after each
    /// open. `softshell-txn` will register one for each keyspace it drops
    /// (ADR-0012, keyspaces are prefixes), from roadmap task M5.2. Once
    /// every live snapshot is at `dropped_at` or later,
    /// [`compact_range`](Self::compact_range) over the prefix removes its
    /// keys at once.
    pub fn add_compaction_filter(&self, prefix: &[u8], dropped_at: Sequence) {
        self.shared.tree().add_filter(prefix, dropped_at);
    }

    /// Removes the compaction filter for `prefix`, and returns whether
    /// there was one.
    pub fn remove_compaction_filter(&self, prefix: &[u8]) -> bool {
        self.shared.tree().remove_filter(prefix)
    }

    /// The visible state: every commit that has reached its durability
    /// point, with every commit before it.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        self.pin(|| self.shared.visible())
    }

    /// The last appended state, which may not be durable yet. Only the
    /// single writer uses it, to read its own earlier commits while they
    /// wait for their sync.
    #[must_use]
    pub fn writer_view(&self) -> Snapshot {
        self.pin(|| self.shared.appended())
    }

    /// A snapshot at the sequence number `sequence` reads, which the tree
    /// reads under its lock, so no compaction misses the snapshot.
    fn pin(&self, sequence: impl FnOnce() -> Sequence) -> Snapshot {
        let pinned = self.shared.tree().pin(sequence);
        Snapshot {
            sequence: pinned.sequence,
            memtables: pinned.memtables,
            version: pinned.version,
            _registration: pinned.registration,
        }
    }

    /// The value of `key` at `at`: the value of the newest put of it at or
    /// before `at`'s sequence number, or `None` when there is none or a
    /// delete came after it.
    ///
    /// It searches the memtables, newest first, then each SST file that
    /// may hold the key: every level-0 file whose key range covers it,
    /// from the newest flush back, then at most one file in each deeper
    /// level. It checks a file's bloom filter before it reads a data block.
    /// `at` must be a snapshot of this storage.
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
    /// batch.put(b"tide", b"low")?;
    /// storage.write(batch, SyncPolicy::Always)?;
    /// let before = storage.snapshot();
    ///
    /// let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    /// batch.put(b"tide", b"high")?;
    /// storage.write(batch, SyncPolicy::Always)?;
    /// storage.flush()?;
    ///
    /// assert_eq!(storage.get(b"tide", &storage.snapshot())?, Some(b"high".to_vec()));
    /// // The older snapshot reads as it did before the flush.
    /// assert_eq!(storage.get(b"tide", &before)?, Some(b"low".to_vec()));
    /// assert_eq!(storage.get(b"moon", &before)?, None);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// The errors of opening and reading an SST file:
    /// [`StorageError::Io`]; [`StorageError::Corruption`] when the file is
    /// damaged; and [`StorageError::Limit`] when it holds a key, a value,
    /// or a block larger than [`StorageOptions::limits`] allows.
    pub fn get(&self, key: &[u8], at: &Snapshot) -> Result<Option<Vec<u8>>, StorageError> {
        iter::get(
            self.shared.tree().tables(),
            &at.memtables,
            &at.version,
            key,
            at.sequence,
        )
    }

    /// The keys in `range` that hold a value at `at`, with their values, in
    /// key order, or in reverse when `direction` is
    /// [`Direction::Reverse`].
    ///
    /// The iterator merges the memtables and the SST files that `at` pins,
    /// and opens only the files whose key range overlaps `range`. It reads
    /// the first version of each source here, so an error opening or
    /// reading one is returned here; a later one is an item. `at` must be a
    /// snapshot of this storage.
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
    /// use softshell_storage::iter::{Direction, KeyRange};
    ///
    /// let storage = Storage::open(Arc::new(MemVfs::new()), Path::new("db"), StorageOptions::default())?;
    /// let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    /// for key in ["shell:1", "shell:2", "tide"] {
    ///     batch.put(key.as_bytes(), b"")?;
    /// }
    /// storage.write(batch, SyncPolicy::Always)?;
    ///
    /// let at = storage.snapshot();
    /// let keys = storage
    ///     .iter(KeyRange::prefix(b"shell:"), &at, Direction::Reverse)?
    ///     .map(|item| item.map(|(key, _)| key))
    ///     .collect::<Result<Vec<_>, _>>()?;
    /// assert_eq!(keys, [b"shell:2".to_vec(), b"shell:1".to_vec()]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Those of [`get`](Self::get), from the first version of each source.
    pub fn iter<'a>(
        &'a self,
        range: KeyRange,
        at: &'a Snapshot,
        direction: Direction,
    ) -> Result<StorageIter<'a>, StorageError> {
        StorageIter::new(
            self.shared.tree().tables(),
            &at.memtables,
            &at.version,
            &range,
            at.sequence,
            direction,
        )
    }

    /// Stops the flush thread and the compaction threads, once each
    /// finishes the flush or compaction it is running, and the WAL syncer
    /// thread, then syncs the WAL, so every commit appended so far is
    /// durable, under every policy, and releases the lock. Memtables left
    /// unflushed are in the WAL, and the next open flushes them. Files that
    /// compactions replaced are deleted once no snapshot pins them, and the
    /// next open deletes the rest.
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

    /// What the storage holds and has done since it was opened: each
    /// level's files and bytes, the bytes commits wrote and the WAL syncs
    /// that made them durable, flushes and compactions, reads through the
    /// block cache and the bloom filters, and how often and how long
    /// backpressure held commits back. See [`StorageStats`].
    #[must_use]
    pub fn stats(&self) -> StorageStats {
        self.shared.stats()
    }

    /// Writes a copy of the database into `dest`, as of the visible state
    /// when it starts, while commits, flushes, and compactions go on. The
    /// copy opens as a database, with the same database ID, holding exactly
    /// the commits that were visible when the checkpoint began.
    ///
    /// `dest` must be an empty directory, or missing; it and its parents
    /// are created. The copy holds every SST file the snapshot's version
    /// lists, copied through the `Vfs`, and one new level-0 SST file for
    /// each memtable that holds a commit of the snapshot. It has no WAL
    /// segment. Every file is synced, and `CURRENT` is written last, so a
    /// copy that a crash or an error cuts short has no `CURRENT`: opening it
    /// fails if it holds an SST file, and otherwise creates a new, empty
    /// database. Delete it, and try again.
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
    /// let vfs = Arc::new(MemVfs::new());
    /// let storage = Storage::open(vfs.clone(), Path::new("db"), StorageOptions::default())?;
    /// let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    /// batch.put(b"tide", b"low")?;
    /// storage.write(batch, SyncPolicy::Always)?;
    /// storage.checkpoint(Path::new("copy"))?;
    ///
    /// let copy = Storage::open(vfs, Path::new("copy"), StorageOptions::default())?;
    /// assert_eq!(copy.get(b"tide", &copy.snapshot())?, Some(b"low".to_vec()));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// - [`StorageError::InvalidInput`] with
    ///   [`InvalidInput::DestinationNotEmpty`](crate::error::InvalidInput::DestinationNotEmpty)
    ///   when `dest` holds anything.
    /// - [`StorageError::Io`] when a file can't be read, written, or
    ///   synced, or `dest` can't be created.
    /// - [`StorageError::Corruption`] when an SST file to copy isn't the
    ///   size the manifest records.
    /// - [`StorageError::Limit`] when a memtable's versions don't fit one
    ///   SST file under [`StorageOptions::limits`].
    ///
    /// None of them halts writes: the database itself is unchanged.
    pub fn checkpoint(&self, dest: &Path) -> Result<(), StorageError> {
        let at = self.snapshot();
        self.shared.checkpoint(
            &crate::checkpoint::Pinned {
                sequence: at.sequence,
                memtables: &at.memtables,
                version: &at.version,
            },
            dest,
        )
    }

    /// Reads every file of the database and checks it, while commits,
    /// flushes, and compactions go on, and returns what it found. The
    /// [`check`](crate::check) module says what it checks.
    ///
    /// It goes on after each problem, so the report lists them all, each
    /// naming its file and, for corruption, the offset in it. Reads find
    /// damage only in the blocks they reach, so run a check to find damage
    /// that no read has reached yet. It reads every byte of every SST file
    /// and live WAL segment, so it takes about as long as reading the whole
    /// database once.
    ///
    /// # Examples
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
    /// batch.put(b"tide", b"low")?;
    /// storage.write(batch, SyncPolicy::Always)?;
    /// storage.flush()?;
    ///
    /// let report = storage.check();
    /// assert!(report.is_sound(), "{report}");
    /// assert_eq!((report.tables, report.entries), (1, 1));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn check(&self) -> CheckReport {
        self.shared.check()
    }

    /// The tree of files, for tests.
    #[cfg(test)]
    pub(crate) fn tree(&self) -> &Tree {
        self.shared.tree()
    }

    /// What `close` and `drop` do, once.
    fn shut_down(&mut self) -> Result<(), StorageError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.shared.stop_background();
        self.shared.stop_syncer();
        let result = self.shared.sync_all();
        self.shared.tree().sweep();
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
