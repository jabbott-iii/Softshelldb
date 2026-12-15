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

//! The engine's two caches, which keep what reads of SST files would
//! otherwise read again (ADR-0008, the engine's own block cache):
//!
//! - The block cache keeps data blocks, after their checksum is verified
//!   and they are decompressed, keyed by file number and offset. It has
//!   [`SHARDS`] shards, each with a lock of its own, so readers on
//!   different threads rarely wait for one another. Each shard keeps an
//!   equal share of `block_cache_bytes`, and charges each block the size of
//!   its contents.
//! - The table cache keeps open SST readers, [`Table`]s, each with its
//!   index and filter blocks, at most `max_open_files` of them, keyed by
//!   file number.
//!
//! Both are least-recently-used (LRU) caches: when a new entry needs room,
//! they evict the entry unused for longest. An entry larger than all the
//! room there is, such as a block larger than its shard's share, isn't
//! kept, so neither cache ever holds more than its capacity. A capacity of
//! 0 turns a cache off.
//!
//! A cache only saves reads. A miss reads the file as if there were no
//! cache, and a hit returns what an earlier read checked. A table is cached
//! only once it opens, so a file that fails to open is tried again by the
//! next read. When the tree deletes a file, it drops the file's reader from
//! the table cache first, so the cache doesn't hold a deleted file open.
//! The file's blocks stay in the block cache until they are evicted: file
//! numbers are never reused while a database is open, so no other file
//! finds them.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hash};
use std::sync::{Arc, Mutex, MutexGuard};

use softshell_core::hash::{FastBuildHasher, FastHashMap};

use crate::db::StorageOptions;
use crate::error::StorageError;
use crate::sst::{Block, Table};

/// The number of shards in the block cache.
pub(crate) const SHARDS: usize = 16;

/// A cache map that charges each entry against a capacity, and evicts the
/// least recently used entries to make room for a new one.
///
/// Lookups and inserts take time logarithmic in the number of entries: the
/// recency order is a `BTreeMap` from each entry's last use, a counter that
/// every lookup and insert advances.
struct Lru<K, V> {
    /// The most the entries' charges may add up to.
    capacity: usize,
    /// What the entries' charges add up to.
    charge: usize,
    entries: FastHashMap<K, Slot<V>>,
    /// Each entry's key, by its last use: the first is the least recently
    /// used.
    uses: BTreeMap<u64, K>,
    /// The use the next lookup or insert counts as.
    next_use: u64,
}

/// An entry of an [`Lru`].
struct Slot<V> {
    value: V,
    charge: usize,
    /// The entry's key in [`Lru::uses`].
    used: u64,
}

impl<K: Copy + Eq + Hash, V: Clone> Lru<K, V> {
    /// An empty cache that holds entries whose charges add up to at most
    /// `capacity`.
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            charge: 0,
            entries: FastHashMap::default(),
            uses: BTreeMap::new(),
            next_use: 0,
        }
    }

    /// Counts a use, and returns its number.
    fn use_once(&mut self) -> u64 {
        let used = self.next_use;
        // At a billion uses a second, 2^64 uses take 584 years, so the
        // counter never wraps in practice. If it did, the recency order
        // would be wrong for a while, and nothing else.
        self.next_use = self.next_use.wrapping_add(1);
        used
    }

    /// The value under `key`, which is now the most recently used, or
    /// `None` when the cache holds none.
    fn get(&mut self, key: &K) -> Option<V> {
        let used = self.use_once();
        let slot = self.entries.get_mut(key)?;
        self.uses.remove(&slot.used);
        slot.used = used;
        self.uses.insert(used, *key);
        Some(slot.value.clone())
    }

    /// Keeps `value` under `key`, charged `charge`, as the most recently
    /// used entry, in place of any value `key` had. It first evicts the
    /// least recently used entries until the new one fits. A value whose
    /// charge alone is over the capacity isn't kept, and evicts nothing.
    fn insert(&mut self, key: K, value: V, charge: usize) {
        self.remove(&key);
        if charge > self.capacity {
            return;
        }
        while self.charge.saturating_add(charge) > self.capacity {
            let Some((_, oldest)) = self.uses.pop_first() else {
                break;
            };
            if let Some(slot) = self.entries.remove(&oldest) {
                self.charge = self.charge.saturating_sub(slot.charge);
            }
        }
        let used = self.use_once();
        self.uses.insert(used, key);
        self.entries.insert(
            key,
            Slot {
                value,
                charge,
                used,
            },
        );
        self.charge = self.charge.saturating_add(charge);
    }

    /// Removes the value under `key`, and returns whether there was one.
    fn remove(&mut self, key: &K) -> bool {
        let Some(slot) = self.entries.remove(key) else {
            return false;
        };
        self.uses.remove(&slot.used);
        self.charge = self.charge.saturating_sub(slot.charge);
        true
    }
}

/// Locks `mutex`, or returns `None` when a panic poisoned it. The cache it
/// guards may then be half changed, so the caller reads the file as if the
/// cache missed, and caches nothing.
fn lock<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    mutex.lock().ok()
}

/// Where a data block is: its file's number, and its offset in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct BlockKey {
    pub(crate) file: u64,
    pub(crate) offset: u64,
}

/// The block cache: data blocks read from SST files, already checked and
/// decompressed, in [`SHARDS`] shards that each hold at most an equal share
/// of the capacity.
pub(crate) struct BlockCache {
    shards: [Mutex<Lru<BlockKey, Arc<Block>>>; SHARDS],
    /// Picks each key's shard.
    hasher: FastBuildHasher,
}

impl BlockCache {
    /// An empty block cache that holds at most `capacity` bytes of block
    /// contents: `capacity / SHARDS` in each shard, rounded down.
    pub(crate) fn new(capacity: usize) -> Self {
        let share = capacity / SHARDS;
        Self {
            shards: std::array::from_fn(|_| Mutex::new(Lru::new(share))),
            hasher: FastBuildHasher::default(),
        }
    }

    /// The shard that holds `key`.
    fn shard(&self, key: BlockKey) -> &Mutex<Lru<BlockKey, Arc<Block>>> {
        let hash = self.hasher.hash_one(key);
        // `SHARDS` isn't 0 and fits a `u64`, so the remainder exists, is
        // below it, and fits a `usize`: the fallback to shard 0 never runs.
        let at = u64::try_from(SHARDS)
            .ok()
            .and_then(|shards| hash.checked_rem(shards))
            .and_then(|at| usize::try_from(at).ok())
            .unwrap_or(0);
        let [first, ..] = &self.shards;
        self.shards.get(at).unwrap_or(first)
    }

    /// The block at `key`, if the cache holds it.
    pub(crate) fn get(&self, key: BlockKey) -> Option<Arc<Block>> {
        lock(self.shard(key))?.get(&key)
    }

    /// Keeps `block` as the block at `key`, evicting the least recently
    /// used blocks of its shard to make room. A block larger than the
    /// shard's share isn't kept.
    pub(crate) fn insert(&self, key: BlockKey, block: &Arc<Block>) {
        if let Some(mut shard) = lock(self.shard(key)) {
            shard.insert(key, Arc::clone(block), block.size());
        }
    }
}

/// The block cache and the table cache of one database.
pub(crate) struct Caches {
    blocks: Arc<BlockCache>,
    /// Open readers, by file number, each charged 1.
    tables: Mutex<Lru<u64, Table>>,
}

impl Caches {
    /// Empty caches: a block cache of `block_cache_bytes`, and a table cache
    /// of at most `max_open_files` readers.
    pub(crate) fn new(block_cache_bytes: usize, max_open_files: usize) -> Self {
        Self {
            blocks: Arc::new(BlockCache::new(block_cache_bytes)),
            tables: Mutex::new(Lru::new(max_open_files)),
        }
    }

    /// The caches that `options` size.
    pub(crate) fn from_options(options: &StorageOptions) -> Self {
        Self::new(options.block_cache_bytes, options.max_open_files)
    }

    /// The reader of file `number`: the cached one, or the one `open` opens
    /// with the block cache, which is then cached. No lock is held while
    /// `open` runs, so two reads that miss at once may both open the file;
    /// the cache then keeps the second.
    ///
    /// # Errors
    ///
    /// Those of `open`. A file that fails to open isn't cached.
    pub(crate) fn table(
        &self,
        number: u64,
        open: impl FnOnce(&Arc<BlockCache>) -> Result<Table, StorageError>,
    ) -> Result<Table, StorageError> {
        if let Some(table) = lock(&self.tables).and_then(|mut tables| tables.get(&number)) {
            return Ok(table);
        }
        let table = open(&self.blocks)?;
        if let Some(mut tables) = lock(&self.tables) {
            tables.insert(number, table.clone(), 1);
        }
        Ok(table)
    }

    /// Drops the reader of file `number` from the table cache, so the file
    /// closes once no read is using it.
    pub(crate) fn forget_table(&self, number: u64) {
        if let Some(mut tables) = lock(&self.tables) {
            tables.remove(&number);
        }
    }
}
