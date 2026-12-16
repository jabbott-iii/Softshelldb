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

//! The commit step: sequence numbers, the commit queue, group commit, and
//! the visible sequence number.
//!
//! A commit goes through two stages. Appending it, under the commit queue's
//! lock, gives its operations the next sequence numbers, writes its batch
//! to the WAL, and applies it to the memtable. Then it waits for its
//! durability point, which its [`SyncPolicy`] sets. The visible sequence
//! number, which readers' snapshots take, advances past a commit only once
//! that commit and every one before it have reached their durability
//! points, so visibility follows commit order (ADR-0011, a commit is
//! visible only after it is durable).
//!
//! Group commit: no thread syncs the WAL on a schedule for
//! [`SyncPolicy::Always`] commits. The first waiting [`CommitTicket`] that
//! finds no sync running becomes the leader. It syncs once, through a
//! second handle on the WAL segment, so appends go on while it syncs, and
//! that one sync covers every commit appended before it started. The other
//! waiters sleep until it is done. A failed write or sync is never retried:
//! it halts writes until the database is reopened.
//!
//! Background syncs: under [`BackgroundMode::Threads`], the WAL syncer
//! thread also syncs the WAL whenever 1 MiB of commits is appended and not
//! yet synced, whatever their policies, so the sync at a switch has little
//! left to write.
//!
//! Switching: once the active memtable's data reaches `memtable_bytes`, the
//! next append first switches to a new memtable and a new WAL segment. It
//! waits for any running sync, syncs the old segment, creates the new one,
//! and only then puts in the new segment's sync handle, so every sync covers
//! the commits appended before it. Recovery reads a torn tail only in the
//! newest segment, so the old segment is synced before the new one exists.
//! The switch queues the full memtable for the flush thread, which writes it
//! to a level-0 SST file (the crate-private `tree` module).
//!
//! Backpressure: under [`BackgroundMode::Threads`], an append first waits,
//! under the commit queue's lock, while compaction or the flush thread
//! falls behind, as the crate-private `backpressure` module describes.
//!
//! Background work: under [`BackgroundMode::Threads`] the flush thread
//! flushes each queued memtable, and compaction threads run each
//! compaction that becomes due. Under [`BackgroundMode::Inline`] the thread
//! that appends a commit does both right after it, and the thread that
//! calls `flush` does both after its switch. A failed flush or compaction
//! halts writes, like a failed WAL write.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use softshell_core::error::Chain;
use softshell_core::limits::Limits;
use softshell_core::log;
use softshell_platform::vfs::WritableFile;

use crate::backpressure::{self, Cause, Rules, SLOWDOWN, Stall};
use crate::batch::WriteBatch;
use crate::compaction::BackgroundMode;
use crate::db::{SYNC_BUCKETS, StorageOptions, StorageStats};
use crate::error::{InvalidInput, Measure, StorageError};
use crate::iter::KeyRange;
use crate::key::Sequence;
use crate::memtable::MemTable;
use crate::tree::{Tree, View, Wait};
use crate::version::Level;
use crate::wal::{SegmentHeader, SegmentWriter};

/// The WAL bytes appended and not yet synced at which the WAL syncer syncs,
/// under [`BackgroundMode::Threads`]. The sync at a memtable switch runs on
/// a committing thread, under the commit queue's lock, and covers whatever
/// is still unsynced. Without these syncs, that can be a whole memtable's
/// commits, 64 MiB by default, which takes seconds on a disk that syncs at
/// 20 MB/s.
const BYTES_PER_SYNC: u64 = 1 << 20;

/// When a commit is durable: the point it must reach before it becomes
/// visible and its [`CommitTicket::wait`] returns.
///
/// Each commit chooses its own policy. Whatever it chooses, it becomes
/// visible only after every commit before it, and recovery restores a
/// prefix of the commit order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SyncPolicy {
    /// Durable once a WAL sync that covers the commit returns, so it
    /// survives a power loss. Group commit shares one sync among every
    /// commit waiting for it.
    Always,
    /// Durable once its batch is written to the WAL file, which survives a
    /// process crash. A syncer thread then syncs the WAL within this
    /// interval, so a power loss can lose the commits of about the last
    /// interval. The interval must not be zero. One too long for
    /// [`Instant`] to hold never fires, and the commit is synced by the
    /// next sync that covers it.
    Interval(Duration),
    /// Durable once its batch is written to the WAL file, which survives a
    /// process crash. Nothing syncs it but a later sync that covers it,
    /// such as the one at close or at a memtable switch, or, under
    /// [`BackgroundMode::Threads`], the WAL syncer's once 1 MiB of commits
    /// is unsynced. So a power loss can lose any commit since the last
    /// sync.
    Never,
}

/// A commit that has been appended, and that [`wait`](Self::wait) waits
/// on until it is durable and visible.
///
/// Dropping a ticket doesn't undo the commit: its batch is in the WAL, and
/// it becomes visible once a later sync covers it, such as the one that
/// the next waiting commit leads.
#[must_use = "a commit isn't acknowledged until its ticket's `wait` returns"]
pub struct CommitTicket {
    shared: Arc<Shared>,
    /// The sequence number of the commit's last operation.
    last: Sequence,
}

impl CommitTicket {
    /// Blocks until this commit and every one before it have reached their
    /// durability points, and returns the commit's last sequence number,
    /// which is then visible. Under [`SyncPolicy::Always`], or behind an
    /// earlier `Always` commit, the first waiter that finds no sync running
    /// syncs the WAL for every waiter.
    ///
    /// # Errors
    ///
    /// - [`StorageError::Io`] when the sync this call led failed. Writes
    ///   are then halted.
    /// - [`StorageError::Halted`] when writes halted before the commit
    ///   became visible.
    pub fn wait(self) -> Result<Sequence, StorageError> {
        let shared = &*self.shared;
        let mut progress = lock(&shared.progress)?;
        loop {
            if progress.visible >= self.last {
                return Ok(self.last);
            }
            if progress.halted {
                return Err(StorageError::Halted);
            }
            // A commit at or before `last` is waiting for a sync, because
            // the others reach their durability points when appended.
            progress = match progress.sync_file.take() {
                Some(file) => shared.lead_sync(progress, file)?,
                None => wait(&shared.changed, progress)?,
            };
        }
    }
}

impl fmt::Debug for CommitTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommitTicket")
            .field("last", &self.last)
            .finish_non_exhaustive()
    }
}

/// Where flushes and compactions run, and how many compaction threads run
/// them under [`BackgroundMode::Threads`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Background {
    mode: BackgroundMode,
    compaction_threads: NonZeroUsize,
}

/// The commit state that a storage engine, its tickets, its WAL syncer, and
/// its flush and compaction threads share.
///
/// Lock order: `queue`, then `progress` or the tree's locks; the tree's
/// `state` lock comes before `progress`, and `stats` comes last. No lock is
/// held across a file operation except `queue`, across the WAL append and a
/// switch, and the tree's install lock, across a flush and a compaction's
/// edit. `queue` is also held while backpressure holds a commit back.
pub(crate) struct Shared {
    /// The limits every key and value must fit, so that replay reads back
    /// every batch the engine writes.
    limits: Limits,
    /// The active memtable's size, in [`MemTable::data_bytes`], at which
    /// the next append switches to a new one.
    memtable_bytes: usize,
    /// The version set, the flush queue, and the manifest.
    tree: Tree,
    /// The commit queue: the active WAL segment and memtable.
    queue: Mutex<Queue>,
    /// Where each commit stands between its append and its visibility.
    progress: Mutex<Progress>,
    /// Signaled when a sync ends, or writes halt.
    changed: Condvar,
    /// Signaled when the syncer's deadline comes sooner, or it must stop.
    syncer_wake: Condvar,
    /// The WAL syncer thread: from open under [`BackgroundMode::Threads`],
    /// and under [`BackgroundMode::Inline`] once a [`SyncPolicy::Interval`]
    /// commit has started it. Taken by no other lock.
    syncer: Mutex<Option<JoinHandle<()>>>,
    /// The flush thread, from open until close. Taken by no other lock.
    flusher: Mutex<Option<JoinHandle<()>>>,
    /// Where flushes and compactions run.
    background: Background,
    /// The compaction threads, from open until close. Taken by no other
    /// lock.
    compactors: Mutex<Vec<JoinHandle<()>>>,
    /// When backpressure holds a commit back, under
    /// [`BackgroundMode::Threads`].
    rules: Rules,
    /// How often and how long backpressure has held commits back.
    stats: Mutex<StorageStats>,
}

/// What appending changes.
struct Queue {
    wal: SegmentWriter,
    memtable: MemTable,
    /// The last sequence number appended, or recovered at open: the next
    /// commit's first is one more.
    last: Sequence,
    /// When commits started to wait [`SLOWDOWN`] each, while they still do.
    slowed_since: Option<Instant>,
}

/// Where the appended commits stand.
struct Progress {
    /// A second handle on the WAL segment, which syncs it. A sync leader
    /// takes it out while it syncs, so `None` means a sync is running.
    sync_file: Option<Box<dyn WritableFile>>,
    /// The last sequence number appended to the WAL.
    appended: Sequence,
    /// The last sequence number that a successful sync covers.
    synced: Sequence,
    /// The visible sequence number: every commit up to it has reached its
    /// durability point.
    visible: Sequence,
    /// The commits after `visible`, in commit order.
    pending: VecDeque<Pending>,
    /// The last sequence number of the last [`SyncPolicy::Interval`]
    /// commit.
    interval_last: Sequence,
    /// When the syncer must sync, while an `Interval` commit isn't synced.
    deadline: Option<Instant>,
    /// The bytes of `appended_bytes` not yet synced at which the syncer
    /// syncs: [`BYTES_PER_SYNC`] under [`BackgroundMode::Threads`], and
    /// `None` under [`BackgroundMode::Inline`], where no thread syncs for
    /// them.
    bytes_per_sync: Option<u64>,
    /// The bytes of the batch records appended to the WAL since open.
    appended_bytes: u64,
    /// The bytes of `appended_bytes` that a successful sync covers.
    synced_bytes: u64,
    /// A write or sync failed: refuse every write.
    halted: bool,
    /// The syncer thread must return.
    stopping: bool,
    /// What the commits and syncs have done since open.
    counts: CommitCounts,
}

/// What the commits and WAL syncs have done since open, for
/// [`Storage::stats`](crate::db::Storage::stats).
#[derive(Clone, Copy, Debug, Default)]
struct CommitCounts {
    /// The commits appended.
    commits: u64,
    /// The commits that the last successful sync covered, counted from
    /// open: every commit up to it is durable.
    synced_commits: u64,
    /// The bytes of the keys and values the commits wrote.
    user_bytes: u64,
    /// The successful WAL syncs.
    wal_syncs: u64,
    /// How many commits each sync made durable, by power of two.
    commits_per_sync: [u64; SYNC_BUCKETS],
}

impl CommitCounts {
    /// Counts the appended commit `batch`. Called with the commit's
    /// `register`, under the same lock, so a sync that covers the commit
    /// counts it.
    fn committed(&mut self, batch: &WriteBatch) {
        self.commits = self.commits.saturating_add(1);
        self.user_bytes = self.user_bytes.saturating_add(user_bytes(batch));
    }

    /// Counts a successful sync that covered every commit up to the
    /// `commits`th since open.
    fn synced(&mut self, commits: u64) {
        let covered = commits.saturating_sub(self.synced_commits);
        self.synced_commits = self.synced_commits.max(commits);
        self.wal_syncs = self.wal_syncs.saturating_add(1);
        if let Some(bucket) = self.commits_per_sync.get_mut(sync_bucket(covered)) {
            *bucket = bucket.saturating_add(1);
        }
    }
}

/// The bytes of `batch`'s keys and values: each put's key and value, and
/// each delete's key, as [`StorageStats::user_bytes`] counts them.
fn user_bytes(batch: &WriteBatch) -> u64 {
    batch.iter().fold(0_u64, |sum, op| {
        let len = op
            .key()
            .len()
            .saturating_add(op.value().map_or(0, <[u8]>::len));
        sum.saturating_add(u64::try_from(len).unwrap_or(u64::MAX))
    })
}

/// The bucket of [`StorageStats::commits_per_sync`] that a sync of
/// `commits` commits falls in: `floor(log2(commits))`, the last bucket for
/// more, and the first for 0, which no sync covers.
fn sync_bucket(commits: u64) -> usize {
    let log = usize::try_from(commits.max(1).ilog2()).unwrap_or(usize::MAX);
    log.min(SYNC_BUCKETS.saturating_sub(1))
}

/// A commit that isn't visible yet.
#[derive(Clone, Copy, Debug)]
struct Pending {
    /// Its last sequence number.
    last: Sequence,
    /// Whether its durability point is a sync, or it reached it when
    /// appended.
    needs_sync: bool,
}

impl Shared {
    /// The commit state for a new WAL segment `wal`, which `sync_file`, a
    /// second handle on the same file, syncs, and an empty memtable, after
    /// recovery left every commit up to `last` durable and visible, under
    /// the limits, sizes, and background work that `options` set.
    pub(crate) fn new(
        tree: Tree,
        wal: SegmentWriter,
        sync_file: Box<dyn WritableFile>,
        last: Sequence,
        options: &StorageOptions,
    ) -> Self {
        Self {
            limits: options.limits,
            memtable_bytes: options.memtable_bytes,
            tree,
            queue: Mutex::new(Queue {
                wal,
                memtable: MemTable::new(),
                last,
                slowed_since: None,
            }),
            progress: Mutex::new(Progress {
                sync_file: Some(sync_file),
                appended: last,
                synced: last,
                visible: last,
                pending: VecDeque::new(),
                interval_last: Sequence::ZERO,
                deadline: None,
                bytes_per_sync: (options.background == BackgroundMode::Threads)
                    .then_some(BYTES_PER_SYNC),
                appended_bytes: 0,
                synced_bytes: 0,
                halted: false,
                stopping: false,
                counts: CommitCounts::default(),
            }),
            changed: Condvar::new(),
            syncer_wake: Condvar::new(),
            syncer: Mutex::new(None),
            flusher: Mutex::new(None),
            background: Background {
                mode: options.background,
                compaction_threads: options.compaction_threads,
            },
            compactors: Mutex::new(Vec::new()),
            rules: Rules::from_options(options),
            stats: Mutex::new(StorageStats::default()),
        }
    }

    /// Appends `batch` as the next commit, under `policy`, and returns its
    /// ticket. See [`Storage::append`](crate::db::Storage::append).
    pub(crate) fn append(
        self: &Arc<Self>,
        batch: &WriteBatch,
        policy: SyncPolicy,
    ) -> Result<CommitTicket, StorageError> {
        // Counted from the call, so time spent behind another stalled
        // commit, waiting for the queue's lock, counts too.
        let deadline = self
            .rules
            .timeout
            .and_then(|timeout| Instant::now().checked_add(timeout));
        check(batch, policy, &self.limits)?;
        if let SyncPolicy::Interval(_) = policy {
            self.start_syncer()?;
        }
        let mut queue = lock(&self.queue)?;
        if lock(&self.progress)?.halted {
            return Err(StorageError::Halted);
        }
        let threads = self.background.mode == BackgroundMode::Threads;
        if threads {
            self.hold_back(&mut queue, deadline)?;
        }
        if !queue.memtable.is_empty() && queue.memtable.data_bytes() >= self.memtable_bytes {
            if threads {
                self.make_room(deadline)?;
            }
            self.switch(&mut queue)?;
        }
        let held = queue.last;
        let numbers = held
            .checked_add(1)
            .and_then(|first| Some((first, batch.last_sequence(first)?)));
        let Some((first, last)) = numbers else {
            // Only after 2^56 − 1 operations. When `held` is the last
            // number there is, the batch's numbers would start past it, so
            // the error counts from `held`, one operation more.
            let (first, count) = match held.checked_add(1) {
                Some(first) => (first, batch.len()),
                None => (held, batch.len().saturating_add(1)),
            };
            return Err(StorageError::InvalidInput(
                InvalidInput::SequenceOutOfRange { first, count },
            ));
        };
        // `check` and the numbers above leave only an I/O error, after
        // which how much of the record reached the file is unknown.
        let before = queue.wal.offset();
        if let Err(error) = queue.wal.append(first, batch) {
            self.halt();
            return Err(error);
        }
        let written = queue.wal.offset().saturating_sub(before);
        // `first` is after the memtable's last number, so this can't fail;
        // if it did, the WAL would hold a batch the memtable doesn't.
        if let Err(error) = queue.memtable.apply(first, batch) {
            self.halt();
            return Err(error);
        }
        // Published before it is registered, so a snapshot whose sequence
        // number covers the commit pins a memtable that holds it.
        self.tree.publish(queue.memtable.clone());
        queue.last = last;
        // Registered under the queue's lock, so commits are pending in
        // commit order.
        let mut progress = lock(&self.progress)?;
        progress.counts.committed(batch);
        let sooner = progress.register(last, policy, Instant::now());
        let bytes_due = progress.wrote(written);
        drop(progress);
        drop(queue);
        if sooner || bytes_due {
            self.syncer_wake.notify_all();
        }
        if self.background.mode == BackgroundMode::Inline {
            self.run_inline()?;
        }
        Ok(CommitTicket {
            shared: Arc::clone(self),
            last,
        })
    }

    /// The version set, the flush queue, the manifest, and the memtable
    /// publish.
    pub(crate) const fn tree(&self) -> &Tree {
        &self.tree
    }

    /// What the engine has done since open: the backpressure counters,
    /// the commits' and syncs', and the tree's. See
    /// [`Storage::stats`](crate::db::Storage::stats).
    pub(crate) fn stats(&self) -> StorageStats {
        // Every field is a counter that is whole on its own, so a lock a
        // panic poisoned still holds counts worth reporting.
        let counts = lock_even_if_poisoned(&self.progress).counts;
        let mut stats = lock_even_if_poisoned(&self.stats).clone();
        stats.user_bytes = counts.user_bytes;
        stats.wal_syncs = counts.wal_syncs;
        stats.commits_per_sync = counts.commits_per_sync;
        self.tree.add_stats(&mut stats);
        stats
    }

    /// Checks every file of the database. See
    /// [`Storage::check`](crate::db::Storage::check).
    pub(crate) fn check(&self) -> crate::check::CheckReport {
        crate::check::run(&self.tree, &self.limits)
    }

    /// Writes a checkpoint as of `at` into `dest`. See
    /// [`Storage::checkpoint`](crate::db::Storage::checkpoint).
    pub(crate) fn checkpoint(
        &self,
        at: &crate::checkpoint::Pinned<'_>,
        dest: &Path,
    ) -> Result<(), StorageError> {
        crate::checkpoint::write(&self.tree, &self.limits, at, dest)
    }

    /// Applies the level-0 rules of backpressure, under the queue's lock:
    /// waits while level 0 holds `l0_stop` files or more, until compaction
    /// brings it below, then waits [`SLOWDOWN`] while it holds
    /// `l0_slowdown` or more. Logs where a slowdown starts and ends.
    ///
    /// # Errors
    ///
    /// [`StorageError::Stalled`] once `deadline` passes during the wait,
    /// and [`StorageError::Halted`] when writes halt before the commit may
    /// go on.
    fn hold_back(&self, queue: &mut Queue, deadline: Option<Instant>) -> Result<(), StorageError> {
        let Rules {
            l0_slowdown,
            l0_stop,
            ..
        } = self.rules;
        let mut files = self.tree.level0_files()?;
        if files >= l0_stop {
            let stall = Stall {
                cause: Cause::Compaction,
                found: files,
                limit: l0_stop,
            };
            files = self.stall(stall, || {
                self.tree
                    .wait_for_level0_below(l0_stop, deadline, &|| self.view())
            })?;
        }
        if files < l0_slowdown {
            if let Some(since) = queue.slowed_since.take() {
                backpressure::log_slowdown_end(since.elapsed(), l0_slowdown);
            }
            return Ok(());
        }
        let started = Instant::now();
        if queue.slowed_since.is_none() {
            queue.slowed_since = Some(started);
            backpressure::log_slowdown_start(files, l0_slowdown);
        }
        thread::sleep(SLOWDOWN);
        self.count(|stats| {
            stats.slowed_commits = stats.slowed_commits.saturating_add(1);
            stats.stall_time = stats.stall_time.saturating_add(started.elapsed());
        });
        if self.halted() {
            return Err(StorageError::Halted);
        }
        Ok(())
    }

    /// Applies the memtable rule of backpressure, before a switch, under
    /// the queue's lock: waits while `max_immutable_memtables` memtables
    /// wait for the flush thread, until it flushes one.
    ///
    /// # Errors
    ///
    /// [`StorageError::Stalled`] once `deadline` passes during the wait,
    /// and [`StorageError::Halted`] when writes halt, or the flush thread
    /// is gone, before a memtable is flushed.
    fn make_room(&self, deadline: Option<Instant>) -> Result<(), StorageError> {
        let max = self.rules.max_immutables;
        let queued = self.tree.immutables()?;
        if queued < max {
            return Ok(());
        }
        let stall = Stall {
            cause: Cause::Flush,
            found: queued,
            limit: max,
        };
        self.stall(stall, || {
            self.tree
                .wait_for_immutables_below(max, deadline, &|| self.view())
        })
        .inspect_err(|error| {
            // Only a halt, or a flush thread gone with memtables left,
            // ends the wait without a flush; nothing will flush them.
            if !matches!(error, StorageError::Stalled) {
                self.halt();
            }
        })
        .map(|_| ())
    }

    /// Runs `wait` as `stall`: counts the stall, logs its start, then its
    /// end with how long it lasted, and adds that to the stall time.
    fn stall(
        &self,
        stall: Stall,
        wait: impl FnOnce() -> Result<usize, StorageError>,
    ) -> Result<usize, StorageError> {
        let started = Instant::now();
        self.count(|stats| match stall.cause {
            Cause::Compaction => {
                stats.compaction_stalls = stats.compaction_stalls.saturating_add(1);
            }
            Cause::Flush => stats.flush_stalls = stats.flush_stalls.saturating_add(1),
        });
        stall.log_start();
        let outcome = wait();
        let waited = started.elapsed();
        self.count(|stats| stats.stall_time = stats.stall_time.saturating_add(waited));
        stall.log_end(&outcome, waited);
        outcome
    }

    /// Changes the backpressure counters.
    fn count(&self, change: impl FnOnce(&mut StorageStats)) {
        change(&mut lock_even_if_poisoned(&self.stats));
    }

    /// The visible sequence number.
    pub(crate) fn visible(&self) -> Sequence {
        lock_even_if_poisoned(&self.progress).visible
    }

    /// The last sequence number appended.
    pub(crate) fn appended(&self) -> Sequence {
        lock_even_if_poisoned(&self.progress).appended
    }

    /// What a compaction needs from the commit progress.
    fn view(&self) -> View {
        let progress = lock_even_if_poisoned(&self.progress);
        View {
            visible: progress.visible,
            halted: progress.halted,
        }
    }

    /// Whether writes are halted.
    fn halted(&self) -> bool {
        lock_even_if_poisoned(&self.progress).halted
    }

    /// Syncs the WAL until every commit appended so far is synced, leading
    /// a sync or waiting for the one running.
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when the sync it led failed, and
    /// [`StorageError::Halted`] when writes are halted, so commits may be
    /// left unsynced.
    pub(crate) fn sync_all(&self) -> Result<(), StorageError> {
        let mut progress = lock(&self.progress)?;
        loop {
            if progress.halted {
                return Err(StorageError::Halted);
            }
            if progress.synced >= progress.appended {
                return Ok(());
            }
            progress = match progress.sync_file.take() {
                Some(file) => self.lead_sync(progress, file)?,
                None => wait(&self.changed, progress)?,
            };
        }
    }

    /// Switches to a new memtable and WAL segment, if the active memtable
    /// holds anything, then waits until the flush thread has flushed every
    /// memtable switched out so far. See
    /// [`Storage::flush`](crate::db::Storage::flush).
    pub(crate) fn flush(&self) -> Result<(), StorageError> {
        let mut queue = lock(&self.queue)?;
        if lock(&self.progress)?.halted {
            return Err(StorageError::Halted);
        }
        if !queue.memtable.is_empty() {
            self.switch(&mut queue)?;
        }
        drop(queue);
        match self.background.mode {
            BackgroundMode::Threads => self.tree.wait_flushed(),
            BackgroundMode::Inline => self.run_inline(),
        }
    }

    /// Flushes every commit appended so far, then merges every file that
    /// may hold a key of `range` into one level: the deepest that holds
    /// such a file, or level 1 when only level 0 does. Each level from 0
    /// down is merged into the one below, all its files in `range` in one
    /// compaction, on the caller's thread; then the files of that level in
    /// `range` that the merges didn't write are rewritten one by one. See
    /// [`Storage::compact_range`](crate::db::Storage::compact_range).
    ///
    /// # Errors
    ///
    /// Those of [`flush`](Self::flush), and those of a compaction, after
    /// which writes are halted.
    pub(crate) fn compact_range(&self, range: &KeyRange) -> Result<(), StorageError> {
        self.flush()?;
        let Some(deepest) = self.tree.deepest_holding(range)? else {
            return Ok(());
        };
        self.compact_into(deepest, range)
            .inspect_err(|_| self.halt())
    }

    /// Merges each level above `deepest`, or above level 1 when `deepest`
    /// is level 0, into the one below, then rewrites each file of that
    /// level in `range` that these merges didn't write, one at a time.
    fn compact_into(&self, deepest: Level, range: &KeyRange) -> Result<(), StorageError> {
        let bottom = Level::new(deepest.get().max(1)).unwrap_or(Level::MAX);
        let mut written = BTreeSet::new();
        for level in (0..bottom.get()).filter_map(Level::new) {
            if let Some(job) = self.tree.reserve_range(level, range, &|| self.view())? {
                written.extend(self.tree.run_job(job, || self.halted())?);
            }
        }
        while let Some(job) = self
            .tree
            .reserve_rewrite(bottom, range, &written, &|| self.view())?
        {
            written.extend(self.tree.run_job(job, || self.halted())?);
        }
        Ok(())
    }

    /// Flushes each memtable queued, then runs each compaction that is
    /// due, on this thread, under [`BackgroundMode::Inline`]. Any failure
    /// halts writes.
    fn run_inline(&self) -> Result<(), StorageError> {
        self.inline_work().inspect_err(|_| self.halt())
    }

    fn inline_work(&self) -> Result<(), StorageError> {
        loop {
            if self.halted() {
                return Err(StorageError::Halted);
            }
            if !self.tree.flush_front()? {
                break;
            }
        }
        while let Some(job) = self.tree.next_job(&|| self.view(), Wait::No)? {
            self.tree.run_job(job, || self.halted())?;
        }
        // Snapshots dropped since the last install may have freed files.
        self.tree.sweep();
        Ok(())
    }

    /// Switches the commit queue to a new memtable and WAL segment, and
    /// queues the old memtable for the flush thread.
    ///
    /// It holds the queue's lock throughout, so no commit is appended to
    /// the old segment after its last sync. Any failure halts writes.
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when syncing the old segment, or creating the
    /// new one, fails, and [`StorageError::Halted`] when writes are halted.
    fn switch(&self, queue: &mut Queue) -> Result<(), StorageError> {
        let old = self.take_synced_handle()?;
        let started = self.start_segment();
        let mut progress = lock_even_if_poisoned(&self.progress);
        let (wal, sync_file) = match started {
            Ok(started) => started,
            Err(error) => {
                progress.sync_file = Some(old);
                drop(progress);
                self.halt();
                return Err(error);
            }
        };
        progress.sync_file = Some(sync_file);
        drop(progress);
        self.changed.notify_all();
        drop(old);
        let segment = wal.number();
        queue.wal = wal;
        let full = std::mem::take(&mut queue.memtable);
        self.tree.queue(full, segment).inspect_err(|_| self.halt())
    }

    /// Takes the sync handle of the active segment once every commit
    /// appended to it is synced: it waits for a running sync, and leads
    /// one if commits are left unsynced.
    fn take_synced_handle(&self) -> Result<Box<dyn WritableFile>, StorageError> {
        let mut progress = lock(&self.progress)?;
        loop {
            if progress.halted {
                return Err(StorageError::Halted);
            }
            progress = match progress.sync_file.take() {
                None => wait(&self.changed, progress)?,
                Some(file) if progress.synced < progress.appended => {
                    self.lead_sync(progress, file)?
                }
                Some(file) => return Ok(file),
            };
        }
    }

    /// Creates the next WAL segment and a second handle on it to sync it.
    fn start_segment(&self) -> Result<(SegmentWriter, Box<dyn WritableFile>), StorageError> {
        let header = SegmentHeader {
            database: self.tree.database(),
            number: self.tree.take_file_number()?,
        };
        let wal = SegmentWriter::create(self.tree.vfs(), self.tree.dir(), header)?;
        let sync_file = self
            .tree
            .vfs()
            .open_append(wal.path())
            .map_err(StorageError::Io)?;
        Ok((wal, sync_file))
    }

    /// Starts the flush thread.
    ///
    /// # Errors
    ///
    /// [`StorageError::Thread`] when the OS can't start it.
    fn start_flusher(self: &Arc<Self>) -> Result<(), StorageError> {
        self.tree.flusher_started()?;
        let shared = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name("softshell-flush".to_owned())
            .spawn(move || shared.run_flusher());
        match spawned {
            Ok(handle) => {
                *lock_even_if_poisoned(&self.flusher) = Some(handle);
                Ok(())
            }
            Err(error) => {
                self.tree.flusher_gone(None);
                Err(StorageError::Thread(error))
            }
        }
    }

    /// Starts the flush thread, the compaction threads, and the WAL syncer,
    /// under [`BackgroundMode::Threads`]; under [`BackgroundMode::Inline`],
    /// none.
    ///
    /// # Errors
    ///
    /// [`StorageError::Thread`] when the OS can't start one. Those already
    /// started are stopped first.
    pub(crate) fn start_background(self: &Arc<Self>) -> Result<(), StorageError> {
        if self.background.mode == BackgroundMode::Inline {
            return Ok(());
        }
        self.start_flusher()?;
        for n in 0..self.background.compaction_threads.get() {
            let shared = Arc::clone(self);
            let spawned = thread::Builder::new()
                .name(format!("softshell-compact-{n}"))
                .spawn(move || shared.run_compactor());
            match spawned {
                Ok(handle) => lock_even_if_poisoned(&self.compactors).push(handle),
                Err(error) => {
                    self.stop_background();
                    return Err(StorageError::Thread(error));
                }
            }
        }
        // It syncs after every `BYTES_PER_SYNC` bytes appended.
        self.start_syncer().inspect_err(|_| self.stop_background())
    }

    /// Stops the flush thread and the compaction threads once each
    /// finishes the flush or compaction it is running, if any, and waits
    /// for them to return.
    pub(crate) fn stop_background(&self) {
        self.tree.stop();
        let handle = lock_even_if_poisoned(&self.flusher).take();
        if let Some(handle) = handle
            && handle.join().is_err()
        {
            log::error!("the flush thread panicked");
        }
        let compactors = std::mem::take(&mut *lock_even_if_poisoned(&self.compactors));
        for handle in compactors {
            if handle.join().is_err() {
                log::error!("a compaction thread panicked");
            }
        }
    }

    /// A compaction thread's body: it runs each compaction that becomes
    /// due, until it must stop, or a compaction fails, which halts writes.
    fn run_compactor(&self) {
        /// Halts writes if the thread panics, so no commit waits on a
        /// compaction that will never come.
        struct HaltOnPanic<'a>(&'a Shared);
        impl Drop for HaltOnPanic<'_> {
            fn drop(&mut self) {
                if thread::panicking() {
                    self.0.halt();
                }
            }
        }
        let _guard = HaltOnPanic(self);
        if let Err(error) = self.compactor_loop() {
            if !matches!(error, StorageError::Halted) {
                log::error!(
                    "a compaction failed, and writes are halted: {}",
                    Chain::new(&error)
                );
            }
            self.halt();
        }
    }

    fn compactor_loop(&self) -> Result<(), StorageError> {
        while let Some(job) = self.tree.next_job(&|| self.view(), Wait::UntilDue)? {
            self.tree.run_job(job, || self.halted())?;
        }
        Ok(())
    }

    /// The flush thread's body: it flushes each memtable queued, oldest
    /// first, until it must stop, or a flush fails, which halts writes.
    fn run_flusher(&self) {
        /// Tells the tree the thread is gone, however it returns.
        struct Gone<'a>(&'a Tree, Option<StorageError>);
        impl Drop for Gone<'_> {
            fn drop(&mut self) {
                self.0.flusher_gone(self.1.take());
            }
        }
        let mut gone = Gone(&self.tree, None);
        if let Err(error) = self.flusher_loop() {
            if !matches!(error, StorageError::Halted) {
                log::error!(
                    "a flush failed, and writes are halted: {}",
                    Chain::new(&error)
                );
            }
            gone.1 = Some(error);
        }
    }

    fn flusher_loop(&self) -> Result<(), StorageError> {
        while self.tree.wait_for_work()? {
            if lock(&self.progress)?.halted {
                return Err(StorageError::Halted);
            }
            if let Err(error) = self.tree.flush_front() {
                self.halt();
                return Err(error);
            }
        }
        Ok(())
    }

    /// Starts the WAL syncer thread, unless it has started.
    ///
    /// # Errors
    ///
    /// [`StorageError::Thread`] when the OS can't start it.
    fn start_syncer(self: &Arc<Self>) -> Result<(), StorageError> {
        let mut syncer = lock_even_if_poisoned(&self.syncer);
        if syncer.is_none() {
            let shared = Arc::clone(self);
            let handle = thread::Builder::new()
                .name("softshell-wal-syncer".to_owned())
                .spawn(move || shared.run_syncer())
                .map_err(StorageError::Thread)?;
            *syncer = Some(handle);
        }
        Ok(())
    }

    /// Stops the WAL syncer thread, if it started, and waits for it to
    /// return.
    pub(crate) fn stop_syncer(&self) {
        lock_even_if_poisoned(&self.progress).stopping = true;
        self.syncer_wake.notify_all();
        let handle = lock_even_if_poisoned(&self.syncer).take();
        if let Some(handle) = handle
            && handle.join().is_err()
        {
            log::error!("the WAL syncer thread panicked");
        }
    }

    /// The WAL syncer thread's body: it syncs the WAL when an
    /// [`SyncPolicy::Interval`] commit's interval runs out, or once
    /// `bytes_per_sync` bytes are appended and not synced, until writes
    /// halt or [`stop_syncer`](Self::stop_syncer) is called.
    fn run_syncer(&self) {
        match self.syncer_loop() {
            // A failed sync halted writes, and later writes report it.
            Ok(()) | Err(StorageError::Halted) => {}
            Err(error) => log::error!(
                "the WAL syncer stopped, and writes are halted: {}",
                Chain::new(&error)
            ),
        }
    }

    fn syncer_loop(&self) -> Result<(), StorageError> {
        let mut progress = lock(&self.progress)?;
        loop {
            if progress.stopping || progress.halted {
                return Ok(());
            }
            let now = Instant::now();
            let due = progress.bytes_due() || progress.deadline.is_some_and(|due| due <= now);
            progress = match (due, progress.deadline) {
                (true, _) => match progress.sync_file.take() {
                    Some(file) => self.lead_sync(progress, file)?,
                    // Another leader is syncing; it may cover what is due,
                    // which clears it.
                    None => wait(&self.changed, progress)?,
                },
                (false, None) => wait(&self.syncer_wake, progress)?,
                (false, Some(due)) => {
                    let timeout = due.saturating_duration_since(now);
                    self.syncer_wake
                        .wait_timeout(progress, timeout)
                        .map_err(|_| StorageError::Halted)?
                        .0
                }
            };
        }
    }

    /// Syncs the WAL as the group-commit leader through `file`, which the
    /// caller took from `progress.sync_file`, covering every commit
    /// appended so far, with `progress`'s lock released during the sync.
    /// Puts `file` back afterward.
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when the sync fails, which halts writes.
    fn lead_sync<'a>(
        &'a self,
        progress: MutexGuard<'a, Progress>,
        mut file: Box<dyn WritableFile>,
    ) -> Result<MutexGuard<'a, Progress>, StorageError> {
        let target = progress.appended;
        let target_bytes = progress.appended_bytes;
        let commits = progress.counts.commits;
        drop(progress);
        let result = file.sync_data();
        let mut progress = match lock(&self.progress) {
            Ok(progress) => progress,
            Err(error) => {
                // The handle is lost with the lock: wake every waiter, so
                // each finds the lock poisoned too.
                self.changed.notify_all();
                return Err(error);
            }
        };
        progress.sync_file = Some(file);
        let outcome = match result {
            Ok(()) => {
                progress.synced(target);
                progress.bytes_synced(target_bytes);
                progress.counts.synced(commits);
                Ok(())
            }
            Err(error) => {
                progress.halted = true;
                self.syncer_wake.notify_all();
                Err(StorageError::Io(error))
            }
        };
        self.changed.notify_all();
        outcome.map(|()| progress)
    }

    /// Refuses every later write, and wakes the waiters, the syncer, the
    /// compaction threads, and stalled commits to find out.
    fn halt(&self) {
        lock_even_if_poisoned(&self.progress).halted = true;
        self.changed.notify_all();
        self.syncer_wake.notify_all();
        self.tree.wake_compactions();
    }
}

impl Progress {
    /// Records the commit whose last sequence number is `last`, appended
    /// under `policy` at `now`, and makes it visible if every commit before
    /// it is. Returns whether the syncer's deadline came sooner.
    fn register(&mut self, last: Sequence, policy: SyncPolicy, now: Instant) -> bool {
        self.appended = last;
        self.pending.push_back(Pending {
            last,
            needs_sync: policy == SyncPolicy::Always,
        });
        self.advance();
        let SyncPolicy::Interval(interval) = policy else {
            return false;
        };
        self.interval_last = last;
        match now.checked_add(interval) {
            Some(due) if self.deadline.is_none_or(|deadline| due < deadline) => {
                self.deadline = Some(due);
                true
            }
            Some(_) | None => false,
        }
    }

    /// Records a successful sync that covers every commit up to `target`.
    fn synced(&mut self, target: Sequence) {
        self.synced = self.synced.max(target);
        if self.interval_last <= self.synced {
            self.deadline = None;
        }
        self.advance();
    }

    /// Records `bytes` more appended to the WAL. Returns whether that
    /// made a sync due by bytes, so the syncer must wake; while one stays
    /// due, the syncer finds it after the sync it waits on.
    fn wrote(&mut self, bytes: u64) -> bool {
        let due_before = self.bytes_due();
        self.appended_bytes = self.appended_bytes.saturating_add(bytes);
        !due_before && self.bytes_due()
    }

    /// Records a successful sync that covers the first `bytes` appended.
    fn bytes_synced(&mut self, bytes: u64) {
        self.synced_bytes = self.synced_bytes.max(bytes);
    }

    /// Whether `bytes_per_sync` bytes or more are appended and not synced.
    fn bytes_due(&self) -> bool {
        self.bytes_per_sync
            .is_some_and(|every| self.appended_bytes.saturating_sub(self.synced_bytes) >= every)
    }

    /// Moves the visible sequence number past each pending commit, in
    /// order, that has reached its durability point.
    fn advance(&mut self) {
        while let Some(&Pending { last, needs_sync }) = self.pending.front() {
            if needs_sync && last > self.synced {
                break;
            }
            self.visible = last;
            self.pending.pop_front();
        }
    }
}

/// Checks what a commit can be refused for before anything is written: an
/// empty batch, a zero interval, and a key or value over `limits`, which
/// replay would refuse.
fn check(batch: &WriteBatch, policy: SyncPolicy, limits: &Limits) -> Result<(), StorageError> {
    if batch.is_empty() {
        return Err(StorageError::InvalidInput(InvalidInput::EmptyBatch));
    }
    if policy == SyncPolicy::Interval(Duration::ZERO) {
        return Err(StorageError::InvalidInput(InvalidInput::ZeroInterval));
    }
    for op in batch {
        check_len(Measure::Key, op.key().len(), limits.max_key_bytes)?;
        if let Some(value) = op.value() {
            check_len(Measure::Value, value.len(), limits.max_document_bytes)?;
        }
    }
    Ok(())
}

fn check_len(what: Measure, len: usize, max: usize) -> Result<(), StorageError> {
    if len <= max {
        return Ok(());
    }
    // A `usize` always fits the `u64` of the 64-bit targets (ADR-0006).
    let bytes = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
    Err(StorageError::Limit {
        what,
        max: bytes(max),
        found: bytes(len),
        location: None,
    })
}

/// Locks `mutex`. A panic while it was held may have left the commit state
/// half changed, so a poisoned lock halts writes.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, StorageError> {
    mutex.lock().map_err(|_| StorageError::Halted)
}

/// Locks `mutex` to read or set one field whose every value is consistent
/// on its own, even after a panic elsewhere.
pub(crate) fn lock_even_if_poisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Waits on `condvar` with `guard`'s lock released.
pub(crate) fn wait<'a, T>(
    condvar: &Condvar,
    guard: MutexGuard<'a, T>,
) -> Result<MutexGuard<'a, T>, StorageError> {
    condvar.wait(guard).map_err(|_| StorageError::Halted)
}
