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

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code adds small, known values"
)]

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::Vfs;

use super::*;
use crate::key::{InternalKey, Sequence, ValueKind};
use crate::sst::{BlockBuilder, BlockKind, TableOptions, TableWriter, table_name};

/// Checks that `lru`'s entries and recency order agree, and that their
/// charges add up to its charge, within its capacity. Returns the charge.
fn check<K: Copy + Eq + Hash + fmt::Debug, V>(lru: &Lru<K, V>) -> usize {
    assert_eq!(lru.entries.len(), lru.uses.len(), "one use for each entry");
    let mut sum = 0;
    for (key, slot) in &lru.entries {
        assert_eq!(lru.uses.get(&slot.used), Some(key), "the use of {key:?}");
        sum += slot.charge;
    }
    assert_eq!(sum, lru.charge, "the charges add up");
    assert!(
        lru.charge <= lru.capacity,
        "{} over {}",
        lru.charge,
        lru.capacity
    );
    lru.charge
}

/// The keys `lru` holds, in order.
fn keys(lru: &Lru<u32, u32>) -> Vec<u32> {
    let keys: BTreeSet<u32> = lru.entries.keys().copied().collect();
    keys.into_iter().collect()
}

#[test]
fn the_least_recently_used_entry_leaves_first() {
    let mut lru = Lru::new(3);
    for key in 1..=3 {
        lru.insert(key, key * 10, 1);
    }
    lru.insert(4, 40, 1);
    assert_eq!(keys(&lru), [2, 3, 4]);
    lru.insert(5, 50, 2);
    assert_eq!(keys(&lru), [4, 5]);
    assert_eq!(check(&lru), 3);
}

#[test]
fn a_lookup_makes_an_entry_the_most_recently_used() {
    let mut lru = Lru::new(3);
    for key in 1..=3 {
        lru.insert(key, key * 10, 1);
    }
    assert_eq!(lru.get(&1), Some(10));
    lru.insert(4, 40, 1);
    assert_eq!(keys(&lru), [1, 3, 4]);
    // A miss changes nothing.
    assert_eq!(lru.get(&2), None);
    lru.insert(5, 50, 1);
    assert_eq!(keys(&lru), [1, 4, 5]);
    check(&lru);
}

#[test]
fn an_entry_larger_than_the_capacity_is_not_kept_and_evicts_nothing() {
    let mut lru = Lru::new(10);
    lru.insert(1, 10, 4);
    lru.insert(2, 20, 11);
    assert_eq!(lru.get(&2), None);
    assert_eq!(keys(&lru), [1]);
    // An entry of exactly the capacity is kept, alone.
    lru.insert(3, 30, 10);
    assert_eq!(keys(&lru), [3]);
    assert_eq!(check(&lru), 10);
}

#[test]
fn inserting_a_key_again_replaces_its_value_and_charge() {
    let mut lru = Lru::new(10);
    lru.insert(1, 10, 6);
    lru.insert(2, 20, 4);
    lru.insert(1, 11, 5);
    // The old charge left before room was made, so nothing was evicted.
    assert_eq!(keys(&lru), [1, 2]);
    assert_eq!(lru.get(&1), Some(11));
    assert_eq!(check(&lru), 9);
    // A replacement too large to keep removes the old value.
    lru.insert(2, 21, 11);
    assert_eq!(keys(&lru), [1]);
    assert_eq!(check(&lru), 5);
}

#[test]
fn remove_says_whether_the_key_was_there() {
    let mut lru = Lru::new(10);
    lru.insert(1, 10, 3);
    assert!(lru.remove(&1));
    assert!(!lru.remove(&1));
    assert_eq!(lru.get(&1), None);
    assert_eq!(check(&lru), 0);
}

#[test]
fn a_zero_capacity_keeps_nothing() {
    let mut lru = Lru::new(0);
    lru.insert(1, 10, 1);
    assert_eq!(lru.get(&1), None);
    assert_eq!(check(&lru), 0);
}

/// A data block holding one version of `user_key` with a value of
/// `value_bytes` bytes.
fn block(user_key: &[u8], value_bytes: usize) -> Arc<Block> {
    let mut builder = BlockBuilder::new();
    let key = InternalKey::new(user_key, Sequence::MAX, ValueKind::Put);
    builder.add(key.as_bytes(), &vec![7; value_bytes]);
    let contents = builder.finish();
    Arc::new(Block::decode(contents, BlockKind::Data, &Limits::default()).unwrap())
}

/// The charge of each shard of `cache`, checked.
fn shard_charges(cache: &BlockCache) -> Vec<usize> {
    cache
        .shards
        .iter()
        .map(|shard| check(&shard.lock().unwrap()))
        .collect()
}

#[test]
fn block_cache_bound() {
    // 16 shards of 4 KiB.
    let capacity = 64 * 1024;
    let share = capacity / SHARDS;
    let cache = BlockCache::new(capacity);
    let mut rng = Pcg32::new(0x5EA_B10C, 0);
    let mut inserted = 0;
    let mut first = None;
    for n in 0..2_000_u64 {
        let key = BlockKey {
            file: rng.range(1..6),
            offset: n * 8192,
        };
        // Some blocks are larger than a shard's share.
        let value_bytes = usize::try_from(rng.range(100..6_000)).unwrap();
        let block = block(&n.to_be_bytes(), value_bytes);
        cache.insert(key, &block);
        inserted += block.size();
        first.get_or_insert(key);
        let charges = shard_charges(&cache);
        for charge in &charges {
            assert!(*charge <= share, "a shard holds {charge} bytes");
        }
        let total: usize = charges.iter().sum();
        assert!(total <= capacity, "the cache holds {total} bytes");
        // The block just inserted is kept unless it is larger than the
        // share.
        let kept = cache.get(key).is_some();
        assert_eq!(kept, block.size() <= share, "block {n} of {}", block.size());
    }
    // The cache filled many times over, and evicted what it held first.
    assert!(inserted > 20 * capacity, "{inserted} bytes inserted");
    assert!(cache.get(first.unwrap()).is_none());
}

#[test]
fn a_cached_block_is_the_block_inserted() {
    let cache = BlockCache::new(64 * 1024);
    let key = BlockKey { file: 3, offset: 0 };
    let block = block(b"a", 10);
    cache.insert(key, &block);
    assert!(Arc::ptr_eq(&cache.get(key).unwrap(), &block));
    // Another offset, or another file, is another block.
    assert!(cache.get(BlockKey { file: 3, offset: 1 }).is_none());
    assert!(cache.get(BlockKey { file: 4, offset: 0 }).is_none());
}

#[test]
fn blocks_spread_over_every_shard() {
    let cache = BlockCache::new(1024 * 1024);
    for n in 0..256 {
        cache.insert(
            BlockKey {
                file: 1,
                offset: n * 4096,
            },
            &block(b"a", 10),
        );
    }
    let charges = shard_charges(&cache);
    assert!(
        charges.iter().all(|charge| *charge > 0),
        "a shard holds nothing: {charges:?}"
    );
}

#[test]
fn a_zero_byte_block_cache_keeps_nothing() {
    let cache = BlockCache::new(0);
    let key = BlockKey { file: 1, offset: 0 };
    cache.insert(key, &block(b"a", 10));
    assert!(cache.get(key).is_none());
}

#[test]
fn a_poisoned_shard_misses_and_keeps_nothing() {
    let cache = BlockCache::new(64 * 1024);
    let key = BlockKey { file: 1, offset: 0 };
    cache.insert(key, &block(b"a", 10));
    std::thread::scope(|scope| {
        let poison = scope.spawn(|| {
            let _shard = cache.shard(key).lock().unwrap();
            panic!("poisons the shard");
        });
        assert!(poison.join().is_err());
    });
    assert!(cache.get(key).is_none());
    let poisoned = cache.shard(key);
    let mut offsets = (1..).map(|n| BlockKey {
        file: 1,
        offset: n * 4096,
    });
    let same = offsets
        .find(|other| std::ptr::eq(cache.shard(*other), poisoned))
        .unwrap();
    cache.insert(same, &block(b"b", 10));
    assert!(cache.get(same).is_none());
    // The other shards go on caching.
    let healthy = offsets
        .find(|other| !std::ptr::eq(cache.shard(*other), poisoned))
        .unwrap();
    cache.insert(healthy, &block(b"c", 10));
    assert!(cache.get(healthy).is_some());
}

fn dir() -> &'static Path {
    Path::new("db")
}

/// Writes SST file `number`, holding one version of each key in `keys`.
fn write_table(vfs: &MemVfs, number: u64, keys: &[&[u8]]) {
    let limits = Limits::default();
    let mut writer =
        TableWriter::create(vfs, dir(), number, TableOptions::default(), &limits).unwrap();
    for (n, key) in (1..).zip(keys) {
        writer
            .add(key, Sequence::new(n).unwrap(), Some(b"value"))
            .unwrap();
    }
    writer.finish().unwrap();
}

/// A `MemVfs` holding SST files 1, 2, and 3.
fn three_tables() -> MemVfs {
    let vfs = MemVfs::new();
    vfs.create_dir_all(dir()).unwrap();
    for number in 1..=3 {
        write_table(&vfs, number, &[b"a", b"b"]);
    }
    vfs
}

/// Opens file `number` through `caches`, counting each open in `opens`.
fn open(
    caches: &Caches,
    vfs: &MemVfs,
    number: u64,
    opens: &Cell<u32>,
) -> Result<Table, StorageError> {
    caches.table(number, |blocks| {
        opens.set(opens.get() + 1);
        Table::open_cached(
            vfs,
            &dir().join(table_name(number)),
            &Limits::default(),
            Arc::clone(blocks),
            number,
        )
    })
}

#[test]
fn the_table_cache_opens_a_file_once() {
    let vfs = three_tables();
    let caches = Caches::new(1024 * 1024, 10);
    let opens = Cell::new(0);
    let first = open(&caches, &vfs, 1, &opens).unwrap();
    let again = open(&caches, &vfs, 1, &opens).unwrap();
    assert_eq!(opens.get(), 1);
    assert_eq!(first.path(), again.path());
    open(&caches, &vfs, 2, &opens).unwrap();
    assert_eq!(opens.get(), 2);
}

#[test]
fn the_table_cache_keeps_at_most_max_open_files() {
    let vfs = three_tables();
    let caches = Caches::new(1024 * 1024, 2);
    let opens = Cell::new(0);
    for number in [1, 2, 1, 3] {
        open(&caches, &vfs, number, &opens).unwrap();
    }
    assert_eq!(opens.get(), 3);
    // File 2 was used least recently, so file 3 took its place.
    open(&caches, &vfs, 1, &opens).unwrap();
    open(&caches, &vfs, 3, &opens).unwrap();
    assert_eq!(opens.get(), 3);
    open(&caches, &vfs, 2, &opens).unwrap();
    assert_eq!(opens.get(), 4);
}

#[test]
fn a_forgotten_table_is_opened_again() {
    let vfs = three_tables();
    let caches = Caches::new(1024 * 1024, 10);
    let opens = Cell::new(0);
    open(&caches, &vfs, 1, &opens).unwrap();
    caches.forget_table(1);
    // Forgetting a file the cache doesn't hold does nothing.
    caches.forget_table(2);
    open(&caches, &vfs, 1, &opens).unwrap();
    assert_eq!(opens.get(), 2);
}

#[test]
fn a_table_that_fails_to_open_is_not_cached() {
    let vfs = three_tables();
    let caches = Caches::new(1024 * 1024, 10);
    let opens = Cell::new(0);
    assert!(matches!(
        open(&caches, &vfs, 9, &opens),
        Err(StorageError::Io(_))
    ));
    write_table(&vfs, 9, &[b"c"]);
    let table = open(&caches, &vfs, 9, &opens).unwrap();
    assert_eq!(opens.get(), 2);
    assert_eq!(table.iter().count(), 1);
}

#[test]
fn a_zero_file_table_cache_opens_every_time() {
    let vfs = three_tables();
    let caches = Caches::new(1024 * 1024, 0);
    let opens = Cell::new(0);
    open(&caches, &vfs, 1, &opens).unwrap();
    open(&caches, &vfs, 1, &opens).unwrap();
    assert_eq!(opens.get(), 2);
}

#[test]
fn tables_of_one_file_share_its_cached_blocks() {
    let vfs = three_tables();
    let caches = Caches::new(1024 * 1024, 0);
    let opens = Cell::new(0);
    // With no table cache, each open is a new reader.
    let first = open(&caches, &vfs, 1, &opens).unwrap();
    let second = open(&caches, &vfs, 1, &opens).unwrap();
    assert_eq!(opens.get(), 2);
    let at = Sequence::MAX;
    assert_eq!(
        first.get(b"a", at).unwrap().unwrap().value(),
        Some(&b"value"[..])
    );
    let key = BlockKey { file: 1, offset: 0 };
    let cached = caches.blocks.get(key).unwrap();
    // The second reader finds the block the first read, and keeps it.
    assert_eq!(
        second.get(b"b", at).unwrap().unwrap().value(),
        Some(&b"value"[..])
    );
    assert!(Arc::ptr_eq(&caches.blocks.get(key).unwrap(), &cached));
    // A table opened without the cache leaves it alone.
    let plain = Table::open(&vfs, &dir().join(table_name(2)), &Limits::default()).unwrap();
    assert!(plain.get(b"a", at).unwrap().is_some());
    assert!(caches.blocks.get(BlockKey { file: 2, offset: 0 }).is_none());
}
