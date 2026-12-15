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

//! The operation counts that CI checks in place of the timing budgets,
//! which only `cargo xtask bench` on the reference machine measures (roadmap
//! task M4.5): the data blocks that point lookups and range scans read,
//! write amplification, and the nodes a memtable insert creates. Each count
//! comes from a `Vfs` that counts calls, `BackgroundMode::Inline`, and fixed
//! seeds, so it is the same on every runner.
//!
//! The tests sit in a module named `op_counts`, so that
//! `cargo test op_counts` selects them.

mod counting;

mod op_counts {
    use std::path::Path;
    use std::sync::Arc;

    use softshell_core::limits::Limits;
    use softshell_core::rng::Pcg32;
    use softshell_platform::vfs::Vfs;
    use softshell_storage::batch::WriteBatch;
    use softshell_storage::commit::SyncPolicy;
    use softshell_storage::compaction::BackgroundMode;
    use softshell_storage::db::{Storage, StorageOptions};
    use softshell_storage::iter::{Direction, KeyRange};

    use super::counting::CountingVfs;

    /// The seed of every random choice here.
    const SEED: u64 = 0x0C0D_E5EA;

    /// The keys in the database that lookups and scans read.
    const KEYS: u64 = 100_000;

    /// The size of a data block before compression: the SST writer's
    /// default, which `Storage` uses.
    const BLOCK_BYTES: u64 = 4096;

    /// The bytes a data-block entry of [`key`] and [`value`] takes with no
    /// prefix shared with the key before it: three one-byte lengths, the
    /// internal key (the user key and 8 bytes of sequence number and kind),
    /// and the value. Every entry takes at most this, and a block's restart
    /// offsets, 4 bytes per 16 entries and 4 for their count, take less
    /// than the prefixes the other 15 entries share. So a block the writer
    /// closes at [`BLOCK_BYTES`] holds at least `BLOCK_BYTES / ENTRY_BYTES`
    /// entries.
    const ENTRY_BYTES: u64 = 3 + 10 + 8 + 16;

    fn dir() -> &'static Path {
        Path::new("db")
    }

    /// The user key of key `n`: 10 bytes, in the order of `n`.
    fn key(n: u64) -> Vec<u8> {
        format!("key{n:07}").into_bytes()
    }

    /// The value of key `n`: 16 bytes.
    fn value(n: u64) -> Vec<u8> {
        format!("value{n:011}").into_bytes()
    }

    /// The `n`th key the database holds: the even ones, so the odd ones
    /// between them are absent.
    fn present(n: u64) -> u64 {
        2 * n
    }

    fn open(vfs: &Arc<CountingVfs>, options: StorageOptions) -> Storage {
        let vfs: Arc<dyn Vfs> = Arc::clone(vfs) as Arc<dyn Vfs>;
        Storage::open(vfs, dir(), options).expect("the database opens")
    }

    /// Commits a put of each key in `keys`, in batches of 1,000.
    fn put_all(storage: &Storage, keys: impl Iterator<Item = u64>) {
        let keys: Vec<u64> = keys.collect();
        for chunk in keys.chunks(1000) {
            let mut batch = WriteBatch::new(1 << 20, &Limits::default());
            for &n in chunk {
                batch
                    .put(&key(n), &value(n))
                    .expect("the put fits the batch");
            }
            storage
                .write(batch, SyncPolicy::Never)
                .expect("the commit succeeds");
        }
    }

    /// A database of [`KEYS`] keys, compacted into one level, with the
    /// block cache off, so every data block a read needs comes from the
    /// `Vfs`. A full scan has opened every file, and the table cache keeps
    /// them, so no later read opens one.
    fn compacted() -> (Arc<CountingVfs>, Storage) {
        let vfs = Arc::new(CountingVfs::new());
        let mut options = StorageOptions::default();
        options.background = BackgroundMode::Inline;
        options.memtable_bytes = 512 * 1024;
        options.block_cache_bytes = 0;
        let storage = open(&vfs, options);
        put_all(&storage, (0..KEYS).map(present));
        storage
            .compact_range(KeyRange::all())
            .expect("the compaction succeeds");
        let at = storage.snapshot();
        let scanned = storage
            .iter(KeyRange::all(), &at, Direction::Forward)
            .expect("the scan starts")
            .count();
        assert_eq!(scanned, usize::try_from(KEYS).expect("KEYS fits a usize"));
        drop(at);
        assert_eq!(vfs.open_tables(), vfs.tables(dir()), "every file is cached");
        (vfs, storage)
    }

    #[test]
    fn point_lookup_present() {
        let (vfs, storage) = compacted();
        let at = storage.snapshot();
        // Every 7th key and the last: several in each data block, which
        // holds over 100, so every block is read. Each lookup in a debug
        // build checks a whole block, so all 100,000 would take seconds
        // more and check no other block.
        let keys = (0..KEYS).step_by(7).chain([KEYS - 1]);
        for n in keys.map(present) {
            let before = vfs.counts();
            let found = storage.get(&key(n), &at).expect("the lookup succeeds");
            let after = vfs.counts();
            assert_eq!(found, Some(value(n)), "key {n}");
            assert_eq!(after.opens, before.opens, "key {n} opened a file");
            // Every key is in one file of one level, so its bloom filter
            // and index lead to exactly one data block.
            assert_eq!(after.reads - before.reads, 1, "key {n}");
        }
    }

    #[test]
    fn point_lookup_absent() {
        let (vfs, storage) = compacted();
        let at = storage.snapshot();
        let mut rng = Pcg32::new(SEED, 1);
        let lookups = 10_000;
        let mut reading = 0;
        for _ in 0..lookups {
            let n = present(rng.range(0..KEYS)) + 1;
            let before = vfs.counts();
            let found = storage.get(&key(n), &at).expect("the lookup succeeds");
            let after = vfs.counts();
            assert_eq!(found, None, "key {n}");
            assert_eq!(after.opens, before.opens, "key {n} opened a file");
            let reads = after.reads - before.reads;
            assert!(reads <= 1, "key {n} read {reads} data blocks");
            reading += reads;
        }
        // At most 1.2%; the bloom filter's expected false-positive rate is
        // about 0.8%.
        assert!(
            reading * 1000 <= lookups * 12,
            "{reading} of {lookups} absent keys read a data block"
        );
    }

    /// The most data blocks a scan of `k` keys may read, from a database in
    /// one level: `ceil(k × ENTRY_BYTES / BLOCK_BYTES)` plus one.
    fn scan_bound(k: u64) -> u64 {
        (k * ENTRY_BYTES).div_ceil(BLOCK_BYTES) + 1
    }

    #[test]
    fn range_scan() {
        let (vfs, storage) = compacted();
        let at = storage.snapshot();
        let mut rng = Pcg32::new(SEED, 2);
        for k in [1, 2, 10, 100, 110, 111, 1_000, 10_000, KEYS] {
            for direction in [Direction::Forward, Direction::Reverse] {
                let first = rng.range(0..KEYS - k + 1);
                let (start, end) = (key(present(first)), key(present(first + k - 1)));
                let range = match direction {
                    Direction::Forward => KeyRange::new(
                        std::ops::Bound::Included(&start),
                        std::ops::Bound::Unbounded,
                    ),
                    Direction::Reverse => {
                        KeyRange::new(std::ops::Bound::Unbounded, std::ops::Bound::Included(&end))
                    }
                };
                let before = vfs.counts();
                let scanned: Vec<Vec<u8>> = storage
                    .iter(range, &at, direction)
                    .expect("the scan starts")
                    .take(usize::try_from(k).expect("k fits a usize"))
                    .map(|item| item.expect("the scan reads").0)
                    .collect();
                let after = vfs.counts();
                let mut expected: Vec<Vec<u8>> =
                    (first..first + k).map(|n| key(present(n))).collect();
                if direction == Direction::Reverse {
                    expected.reverse();
                }
                assert_eq!(scanned, expected, "{k} keys {direction:?} from {first}");
                assert_eq!(after.opens, before.opens, "the scan opened a file");
                let reads = after.reads - before.reads;
                assert!(
                    reads <= scan_bound(k),
                    "{k} keys {direction:?} from {first} read {reads} data blocks, over {}",
                    scan_bound(k)
                );
            }
        }
    }

    #[test]
    fn write_amplification() {
        let vfs = Arc::new(CountingVfs::new());
        // The default sizes scaled down 4,096 times, so the workload fills
        // levels 1 to 3.
        let mut options = StorageOptions::default();
        options.background = BackgroundMode::Inline;
        options.memtable_bytes = 16 * 1024;
        options.target_file_bytes = 16 * 1024;
        options.l1_target_bytes = std::num::NonZeroU64::new(64 * 1024).expect("not 0");
        let storage = open(&vfs, options);
        // 12,500 puts of 100 random bytes each to keys drawn from 12,500,
        // so about a third of them replace an earlier value.
        let mut rng = Pcg32::new(SEED, 3);
        let mut written = 0;
        for _ in 0..125 {
            let mut batch = WriteBatch::new(1 << 20, &Limits::default());
            for _ in 0..100 {
                let key = key(rng.range(0..12_500));
                let value: Vec<u8> = (0..25).flat_map(|_| rng.next_u32().to_le_bytes()).collect();
                batch.put(&key, &value).expect("the put fits the batch");
                written += u64::try_from(key.len() + value.len()).expect("fits a u64");
            }
            storage
                .write(batch, SyncPolicy::Never)
                .expect("the commit succeeds");
        }
        // Every byte written reaches an SST file at least once.
        storage.flush().expect("the flush succeeds");
        let flushed_and_compacted = vfs.counts().written;
        // The budget in docs/00-overview.md: at most 15 times.
        assert!(
            flushed_and_compacted <= 15 * written,
            "flushes and compactions wrote {flushed_and_compacted} bytes for {written}"
        );
        assert!(
            flushed_and_compacted >= written / 2,
            "flushes and compactions wrote {flushed_and_compacted} bytes for {written}"
        );
    }

    #[cfg(feature = "dev")]
    #[test]
    fn memtable_insert_allocations() {
        use softshell_storage::key::Sequence;
        use softshell_storage::memtable::MemTable;

        let mut rng = Pcg32::new(SEED, 4);
        let mut memtable = MemTable::new();
        let (mut root_splits, mut branch_splits) = (0, 0);
        for n in 1..=20_000 {
            let mut batch = WriteBatch::new(1024, &Limits::default());
            batch
                .put(&rng.next_u64().to_be_bytes(), b"v")
                .expect("the put fits the batch");
            // Every other insert has a snapshot that shares every node.
            let snapshot = (n % 2 == 0).then(|| memtable.clone());
            let before = memtable.node_counts();
            memtable
                .apply(Sequence::new(n).expect("in range"), &batch)
                .expect("the batch applies");
            let after = memtable.node_counts();
            let created = after.created - before.created;
            let added = after.nodes - before.nodes;
            let levels = u64::try_from(before.depth).expect("fits a u64");
            // At most one node per level, plus one per node added by a
            // split: exactly that with a snapshot, which makes every node
            // on the path a copy, and only the added nodes without one.
            assert!(created <= levels + added, "insert {n}");
            let copies = if snapshot.is_some() { levels } else { 0 };
            assert_eq!(created, copies + added, "insert {n}");
            if after.depth > before.depth {
                root_splits += 1;
            } else if added >= 2 {
                branch_splits += 1;
            }
        }
        assert!(root_splits >= 2, "{root_splits} root splits");
        assert!(branch_splits > 0, "no branch below the root split");
    }
}
