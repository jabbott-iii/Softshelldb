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

#![forbid(unsafe_code)]

//! `softshell-storage` will be the storage engine: a log-structured merge tree (LSM tree) that
//! keeps ordered byte keys and values on disk, with atomic write batches, snapshots, and durable
//! commits. Today it has the engine's first layer: sequence numbers and internal keys, write
//! batches, the write-ahead log (WAL) that records each batch before it is applied, with its
//! replay after a crash, and the memtable, which holds the newest writes in memory in key order.
//! Over them, it has the write path: commits numbered in order, synced with group commit under a
//! choice of sync policies, and visible to snapshots only once durable. It also writes and reads
//! sorted string tables (SSTs), the immutable files that full memtables are flushed to, each with
//! a bloom filter that lets a lookup skip a file without the key. A background thread flushes each
//! full memtable to one, and the manifest records which files are live. Reopening a database
//! recovers every durable commit from those files and the WAL. Reads at a snapshot find a key's
//! newest value, or walk a range of keys in either direction, across every memtable and file.
//! Leveled compaction merges the files level by level, in background threads or on the committing
//! thread, and drops the versions no reader can see, including a dropped key prefix's. While the
//! background threads fall behind, backpressure slows commits down, then stops them. A block cache
//! and a table cache keep the data blocks and the open files that reads need again. A checkpoint
//! copies the database as of one snapshot into a directory where it opens as a database, an
//! integrity check reads every file and reports every problem it finds, and stats count what the
//! engine holds and has done since it opened.
//!
//! It depends on `softshell-core`, `softshell-platform`, whose `Vfs` trait is its only way to
//! files, and `softshell-codec`, whose record framing the WAL uses. It contains no `unsafe` code.
//! Applications aren't meant to use it directly: the `softshelldb` crate will build on it and
//! re-export what callers need. Its design is in [`docs/subsystems/storage-engine.md`].
//!
//! [`docs/subsystems/storage-engine.md`]: https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/storage-engine.md
//!
//! # The parts
//!
//! - Keys: [`key::Sequence`], the 56-bit number each operation gets in commit order;
//!   [`key::ValueKind`], a put or a delete's tombstone; and [`key::InternalKey`], one version of
//!   a user key, which sorts by user key and then newest first.
//! - Write batches: [`batch::WriteBatch`], puts and deletes that commit together, bounded in
//!   size, with [`batch::WriteBatch::encode`] and [`batch::WriteBatch::decode`] for its WAL
//!   record. [`batch::BatchError`] says why a record doesn't decode.
//! - The WAL: [`wal::SegmentWriter`] creates a segment and appends batches to it, and
//!   [`wal::Replayer`] reads segments back in order, checking each, and reports a
//!   [`wal::TornTail`] that a crash left at the end of the newest.
//! - The memtable: [`memtable::MemTable`], every version that the applied batches wrote, in
//!   internal-key order, in a persistent copy-on-write B-tree whose clones are snapshots.
//!   [`memtable::MemTable::get`] finds a key's newest version at a sequence number, and
//!   [`memtable::MemTable::range`] walks the versions of a range of user keys in either
//!   direction. With the `dev` feature, `MemTable::node_counts` reports the tree's nodes and the
//!   nodes its inserts created.
//! - The write path: [`db::Storage`] creates a database and commits batches.
//!   [`db::Storage::append`] numbers a commit and writes it to the WAL and the memtable, and its
//!   [`commit::CommitTicket`] waits until the commit is durable, as its [`commit::SyncPolicy`]
//!   says. [`db::Snapshot`] is the state a reader sees: every commit up to a sequence number.
//! - Flushing and recovery: [`db::Storage::open`] reopens a database, or creates one, and
//!   [`db::Storage::flush`] writes every commit so far to SST files. The [`manifest`] module
//!   holds the files that say which SST files are live: [`manifest::VersionEdit`], one change to
//!   the files of each level, which [`manifest::ManifestWriter`] appends to the manifest and
//!   [`manifest::replay`] reads back into a [`version::VersionSet`]; `CURRENT`, which names the
//!   live manifest; and `IDENTITY`, which holds the database's ID.
//! - Reads: [`db::Storage::get`] finds a key's value at a [`db::Snapshot`], and
//!   [`db::Storage::iter`] walks the keys of an [`iter::KeyRange`] in the [`iter::Direction`] it is
//!   given, as an [`iter::StorageIter`] that merges every memtable and SST file the snapshot pins.
//!   [`db::StorageOptions::block_cache_bytes`] and [`db::StorageOptions::max_open_files`] size the
//!   caches that keep checked data blocks and open SST files for reads and compactions.
//! - Compaction: [`compaction::BackgroundMode`] says whether flushes and compactions run on
//!   threads of their own or on the committing thread. [`db::Storage::compact_range`] compacts
//!   every file that may hold a key of a range on the caller's thread, and
//!   [`db::Storage::add_compaction_filter`] makes compactions drop a key prefix's older versions.
//! - Backpressure: [`db::StorageOptions::l0_slowdown`], [`db::StorageOptions::l0_stop`], and
//!   [`db::StorageOptions::max_immutable_memtables`] say when a commit waits for compaction or a
//!   flush, and [`db::StorageOptions::stall_timeout`] how long it may.
//! - Checkpoints, checks, and stats: [`db::Storage::checkpoint`] writes a copy of the database
//!   that holds exactly the commits visible when it began. [`db::Storage::check`] reads every
//!   block of every live file, and returns a [`check::CheckReport`] of every problem, each naming
//!   its file and offset. [`db::Storage::stats`] returns [`db::StorageStats`]: each level's
//!   [`db::LevelStats`], WAL syncs with a histogram of commits per sync, flush and compaction
//!   work, block cache and bloom filter counts, the commits backpressure held back, and write and
//!   space amplification.
//!   With the `dev` feature, every flush and compaction checks the level invariants after it
//!   installs its files, and panics on a broken one.
//! - SST files: [`sst::TableWriter`] writes versions in internal-key order to a new file, and
//!   [`sst::Table`] opens one, checking its layout before it reads a block, then finds a key's
//!   newest version at a sequence number with [`sst::Table::get`] or walks a range with
//!   [`sst::Table::range`]. [`sst::Block`] and [`sst::BlockCursor`] decode and walk one block,
//!   and [`bloom::BloomFilter`] answers whether a file may hold a user key.
//! - Errors: [`error::StorageError`], whose variants keep corruption, I/O, limit, and usage
//!   errors apart, and [`error::CorruptionDetail`], which says what is wrong with a file.
//!
//! # Example
//!
//! Logging two batches, then replaying them after a crash cut the second short:
//!
//! ```
//! use std::collections::BTreeSet;
//! use std::path::Path;
//!
//! use softshell_core::id::Id;
//! use softshell_core::limits::Limits;
//! use softshell_platform::mem::MemVfs;
//! use softshell_platform::vfs::Vfs;
//! use softshell_storage::batch::WriteBatch;
//! use softshell_storage::key::Sequence;
//! use softshell_storage::wal::{Replayer, SegmentHeader, SegmentWriter};
//!
//! let vfs = MemVfs::new();
//! let dir = Path::new("db");
//! vfs.create_dir_all(dir)?;
//! let limits = Limits::default();
//! let database = Id::from_u128(0x5EA);
//! let header = SegmentHeader { database, number: 1 };
//!
//! let mut wal = SegmentWriter::create(&vfs, dir, header)?;
//! let mut batch = WriteBatch::new(1 << 20, &limits);
//! batch.put(b"shell", b"soft")?;
//! wal.append(Sequence::new(1).ok_or("range")?, &batch)?;
//! wal.sync()?;
//! let synced = vfs.file_size(wal.path())?;
//! wal.append(Sequence::new(2).ok_or("range")?, &batch)?;
//! drop(wal);
//!
//! // A crash cut the unsynced second batch short by a byte.
//! let path = dir.join("000001.wal");
//! let mut bytes = vec![0; usize::try_from(vfs.file_size(&path)? - 1)?];
//! vfs.open_read(&path)?.read_exact_at(0, &mut bytes)?;
//! vfs.remove(&path)?;
//! vfs.create_new(&path)?.append(&bytes)?;
//!
//! let mut replayer = Replayer::new(database, Sequence::ZERO, limits);
//! let mut batches = Vec::new();
//! let torn = replayer.replay(&vfs, dir, &BTreeSet::from([1]), |first, batch| {
//!     batches.push((first.get(), batch.len()));
//!     Ok(())
//! })?;
//! assert_eq!(batches, [(1, 1)]);
//! let torn = torn.ok_or("no torn tail")?;
//! assert_eq!(torn.offset, synced);
//! assert_eq!(replayer.last_sequence().get(), 1);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Using it safely
//!
//! - A [`batch::WriteBatch`] refuses a key, a value, or a total size over the bounds it was made
//!   with, so every batch can be written and read back under the same
//!   [`Limits`](softshell_core::limits::Limits). Replaying with smaller limits than a segment was
//!   written with fails with [`error::StorageError::Limit`], never with a silent skip.
//! - A segment holds no bytes back: [`wal::SegmentWriter::append`] writes each batch in one call,
//!   but nothing is durable until [`wal::SegmentWriter::sync`] returns. After a failed append or
//!   sync, stop writing (ADR-0011, a failed sync halts writes).
//! - Never append after a [`wal::TornTail`]: start a new segment, so the torn one stays the last
//!   it was. A segment that is no longer the newest is read as whole, and any damage in it is
//!   corruption.
//! - A [`memtable::MemTable`] takes batches in sequence-number order only: each must start after
//!   the last number it holds. A clone costs one `Arc` clone and never changes, so a reader thread
//!   can keep one while the writer goes on applying batches to the original.
//! - A commit becomes visible only once it and every commit before it are durable, so a
//!   [`commit::SyncPolicy::Never`] commit behind an unsynced [`commit::SyncPolicy::Always`] one
//!   waits for that sync. After a failed WAL write or sync, every later commit returns
//!   [`error::StorageError::Halted`], and the engine never retries the sync (ADR-0011).
//! - One [`db::Storage`] at a time may hold a directory: a second open fails with
//!   [`error::StorageError::Locked`]. Close it with [`db::Storage::close`], which syncs every
//!   commit; dropping it does the same but can only log an error. Open a database with limits at
//!   least as large as those it was written with, or replay fails with
//!   [`error::StorageError::Limit`].
//! - A failed flush or compaction halts writes like a failed WAL sync. [`db::Storage::flush`]
//!   returns a flush thread's failure to the first caller that waits after it, and
//!   [`error::StorageError::Halted`] after that; a compaction thread logs its failure, and the
//!   next write returns `Halted`. Under [`compaction::BackgroundMode::Inline`], the `append`,
//!   `flush`, or `compact_range` whose work failed returns the failure. Reopen the database to
//!   recover.
//! - [`sst::TableWriter`] takes versions in strictly increasing internal-key order only, and
//!   refuses a table with no entries. It writes to `tmp/` and renames the file into place only
//!   when [`sst::TableWriter::finish`] succeeds, so a dropped or failed writer leaves its file in
//!   `tmp/`. [`sst::Table::open`] rejects a block handle outside the file, or over
//!   [`Limits::max_decompressed_bytes`](softshell_core::limits::Limits::max_decompressed_bytes),
//!   before it reads or allocates for the block. Open a table with limits at least as large as
//!   those it was written with: a key, value, or block over the reader's limits is
//!   [`error::StorageError::Limit`], not corruption.
//! - A [`db::Snapshot`] pins the memtables and the list of SST files that hold its commits, so a
//!   flush or a compaction never changes what it reads, and it keeps those memtables in memory,
//!   and the files compactions replaced on disk, while it lives.
//!   Read at a snapshot only through the [`db::Storage`] that took it. An [`iter::StorageIter`]
//!   borrows both. After it returns an error, such as [`error::StorageError::Corruption`] for a
//!   damaged file, it returns `None`.
//! - Compaction filters live in memory only: register them again after each open, or a later
//!   compaction keeps the versions they would have dropped.
//! - Reads keep up to [`db::StorageOptions::block_cache_bytes`] of data blocks in memory, 64 MiB
//!   by default, and up to [`db::StorageOptions::max_open_files`] SST files open, 1,000 by
//!   default, besides the files that reads in progress hold. A value of 0 turns that cache off.
//! - Under [`compaction::BackgroundMode::Threads`], a commit may wait, with no bound by default,
//!   while compaction or the flush thread falls behind, and the commits behind it wait too. Set
//!   [`db::StorageOptions::stall_timeout`] to bound the wait: a commit that runs out of time
//!   returns [`error::StorageError::Stalled`], having written nothing, and writes go on.
//! - A checkpoint's destination must be empty or missing. A checkpoint that fails never halts
//!   writes, but it leaves the destination without `CURRENT`, so opening it fails or creates a
//!   new, empty database: delete it and try again.
//! - [`db::Storage::check`] reads every byte of every SST file and live WAL segment, so it costs
//!   about as much as reading the whole database. It runs while writes go on, and holds the lock
//!   that flushes and compactions take to install their files only while it reads `IDENTITY`,
//!   `CURRENT`, and the manifest. As at open, damage
//!   in the newest WAL segment's last 32 KiB block of the kind a cut-short write leaves reads as
//!   a torn tail, not a problem.
//! - [`batch::WriteBatch`]'s, [`wal::SegmentWriter`]'s, the memtable types', the write path's
//!   types', the read types', the SST types', the manifest and version types', and the compaction
//!   types' `Debug`, every error's `Display`, and [`check::CheckReport`]'s `Debug` and `Display`,
//!   show no byte of a key or a value, so they are safe to log.

mod backpressure;
pub mod batch;
pub mod bloom;
mod cache;
pub mod check;
mod checkpoint;
pub mod commit;
pub mod compaction;
pub mod db;
pub mod error;
pub mod iter;
pub mod key;
pub mod manifest;
pub mod memtable;
mod recovery;
pub mod sst;
mod tree;
pub mod version;
pub mod wal;

// The README's examples are compiled as doc tests too.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
