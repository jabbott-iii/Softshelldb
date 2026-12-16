# Subsystem: `softshell-storage`

`softshell-storage` will be the storage engine: a log-structured merge tree (LSM tree) that keeps
ordered byte keys and byte values on disk, with atomic write batches, snapshots, and durable
commits. It guarantees that a commit acknowledged under the `Always` sync policy survives a
process crash or a power loss, that corrupted bytes are reported as corruption and never served as
data, and that no file it reads can make it panic or allocate past `Limits`. It knows nothing of
keyspaces, transactions, or data models; `softshell-txn` builds those on top. The records that
shaped it are ADR-0007 (an LSM tree with leveled compaction), ADR-0008 (positional reads through
the engine's own block cache, no `mmap`), ADR-0009 (a persistent copy-on-write B-tree memtable),
ADR-0011 (a commit is visible only after it is durable, and a failed sync halts writes), ADR-0016
(CRC-32C on every record and block, and versioned formats), ADR-0017 (limits on every input), and
ADR-0018 (fault injection and crash tests). Like every crate, it contains no `unsafe` code
(ADR-0003), and it reaches files only through the `Vfs` trait in `softshell-platform`, so
`FaultVfs` can fail or crash any file operation.

## Why an LSM tree

The three data models all reduce to an ordered key-value store, and their writes are mostly small
and scattered: a document plus its index entries, or an edge plus two adjacency keys. An LSM tree
turns those scattered writes into sequential appends. Each write goes first to the write-ahead log
(WAL), a file that records every change before it is applied, and then to the memtable, a sorted
table in memory. When the memtable fills, the engine writes it out as a sorted string table (SST),
a sorted file that never changes once written. Background compaction merges SST files, keeping
newer versions of each key and dropping older ones.

Files that never change make crash recovery and checksumming straightforward: a file is either
fully installed by the manifest (the log that lists the live files) or ignored. The design gives
up some read speed, because a point read may look in several files, and it rewrites data during
compaction. Bloom filters keep the extra reads to about one disk read per lookup, and the
benchmarks in M4.5 measure the rewrite cost (write amplification: bytes written to disk per byte
a caller wrote) against the budgets in [`docs/00-overview.md`](../00-overview.md#budgets).

The alternatives, a B+tree that updates pages in place and a lock-free skip list for the memtable,
both lean on `unsafe` code or memory-mapped files in practice, which ADR-0003 rules out.

## Modules

M3.1 built `key`, `error`, `batch`, and `wal`, M3.2 built `memtable`, M3.3 built `commit` and the
write half of `db`, M3.4 built `sst` and `bloom`, M3.5 built `manifest`, `version`, the
crate-private `tree` and `recovery`, and `Storage::flush`, M3.6 built `iter` and the read half
of `db`, M4.1 built `compaction`, M4.2 built the crate-private `backpressure`, M4.3 built the
crate-private `cache`, and M4.4 built `check` and the crate-private `checkpoint`. The task column
names the task that builds each of the others.

| Module | Provides | Task |
| :- | :- | :- |
| `key` | `Sequence`, `ValueKind`, and `InternalKey`, one version of a user key | M3.1 |
| `error` | `StorageError`, and `CorruptionDetail`, which says what is wrong with a file | M3.1 |
| `batch` | `WriteBatch`: an ordered list of puts and deletes, applied atomically | M3.1 |
| `wal` | WAL segment writer and reader over the record framing from M2.4, and WAL replay | M3.1 |
| `memtable` | The persistent copy-on-write B-tree and its iterators | M3.2 |
| `commit` | Sequence numbers, the commit queue, group commit, and the visible sequence number | M3.3 |
| `sst` | The SST writer and reader: data, index, filter, and properties blocks, and the footer | M3.4 |
| `bloom` | Building and probing bloom filters | M3.4 |
| `manifest` | Version edits, the manifest log, `CURRENT`, and `IDENTITY` | M3.5 |
| `version` | `Version`, the files of each level, shared through `Arc`, and `VersionSet` | M3.5 |
| `tree` (crate-private) | The version set, the flush queue, the flush thread's work, manifest rotation, and, from M4.1, the files compactions hold and the snapshot list | M3.5 |
| `recovery` (crate-private) | What `open` reads, replays, writes, and deletes before the first commit | M3.5 |
| `iter` | `KeyRange`, `Direction`, and `StorageIter`: point reads, and merging, level, and bounded iterators, forward and reverse | M3.6 |
| `compaction` | `BackgroundMode`, and the crate-private scores, picking, merging, output splitting, and compaction filters; the threads that run them live in `commit` | M4.1 |
| `backpressure` (crate-private) | The slowdown and stall thresholds, their log lines, and the stall causes; `commit` applies them, and the tree waits | M4.2 |
| `cache` (crate-private) | The sharded block cache and the table cache of open readers | M4.3 |
| `check` | `CheckReport`, and the integrity check that `Storage::check` runs | M4.4 |
| `checkpoint` (crate-private) | What `Storage::checkpoint` copies and writes | M4.4 |
| `db` | `Storage`: open, write, read, iterate, flush, compact, checkpoint, check, stats, and close; `StorageOptions` and `StorageStats` | M3.3–M4.4 |

## The public interface

M3.3 built the write half as sketched here: `open`, `append`, `write`, `snapshot`, `writer_view`,
and `close`, in the `db` module, with `CommitTicket` and `SyncPolicy` in `commit`. M3.5 built
`flush` and the open that recovers. M3.6 built the read half, `get` and `iter`, with `KeyRange`,
`Direction`, and `StorageIter` in the `iter` module. M4.1 built `compact_range` and the
compaction filter calls. M4.2 built `stats`, with the backpressure counters only. M4.4 built
`checkpoint`, `check`, and the rest of `StorageStats`, as sketched here.

```rust
pub struct Storage { /* … */ }

impl Storage {
    pub fn open(vfs: Arc<dyn Vfs>, dir: &Path, options: StorageOptions) -> Result<Storage, StorageError>;

    /// Assigns sequence numbers, appends to the WAL, and applies to the memtable. Returns
    /// before the commit is durable; the caller waits on the ticket.
    pub fn append(&self, batch: WriteBatch, sync: SyncPolicy) -> Result<CommitTicket, StorageError>;
    /// `append` followed by `CommitTicket::wait`.
    pub fn write(&self, batch: WriteBatch, sync: SyncPolicy) -> Result<Sequence, StorageError>;

    /// The visible state: every commit that has reached its durability point.
    pub fn snapshot(&self) -> Snapshot;
    /// The last appended state, which may not be durable yet. Only the single writer uses it.
    pub fn writer_view(&self) -> Snapshot;

    pub fn get(&self, key: &[u8], at: &Snapshot) -> Result<Option<Vec<u8>>, StorageError>;
    /// Items are `Result<(key, value), StorageError>`.
    pub fn iter<'a>(&'a self, range: KeyRange, at: &'a Snapshot, dir: Direction) -> Result<StorageIter<'a>, StorageError>;

    pub fn flush(&self) -> Result<(), StorageError>;
    pub fn compact_range(&self, range: KeyRange) -> Result<(), StorageError>;
    /// Compactions drop the versions under `prefix` older than `dropped_at`.
    pub fn add_compaction_filter(&self, prefix: &[u8], dropped_at: Sequence);
    pub fn remove_compaction_filter(&self, prefix: &[u8]) -> bool;
    pub fn checkpoint(&self, dest: &Path) -> Result<(), StorageError>;
    pub fn check(&self) -> CheckReport;
    pub fn stats(&self) -> StorageStats;
    pub fn close(self) -> Result<(), StorageError>;
}

impl CommitTicket {
    /// Blocks until this commit and every earlier one reach their durability points.
    pub fn wait(self) -> Result<Sequence, StorageError>;
}
```

`StorageError` keeps the kinds that "Errors" in [`docs/01-architecture.md`](../01-architecture.md)
lists apart: `Corruption { file, offset, detail }`, `Io`, `Limit`, `InvalidInput`, `Halted`, and
`Locked`, plus `Stalled` (a commit waited longer than `stall_timeout`) and `Closed`. M3.1 built the
first four, which the WAL needs, M3.3 built `Halted`, M3.5 built `Locked`, and M4.2 built
`Stalled`; a later task adds `Closed`. M3.3 also added `Thread(io::Error)`: the OS couldn't start
a thread the engine needs, such as the WAL syncer, which a caller handles as an I/O error.

The code settles what the sketch left open:

- **Opening:** in M3.3, `open` created a new database only, as the user chose on December 5,
  2026. Since M3.5 it creates `dir` and its parents if they are missing, locks `LOCK` with
  `Vfs::lock_exclusive`, and recovers as "Recovery" describes. A second open of the same directory,
  from this process or another, fails with `Locked`, which carries the `Vfs` error. A new
  database's ID takes its random bits from a `Pcg32` seeded by the standard library's
  `RandomState`, because `OsEntropy` is built on Linux only until M1.3 and M1.4. Open then starts
  the flush thread, `softshell-flush`, and, since M4.1, the compaction threads, unless
  `background` is `BackgroundMode::Inline`, which starts neither. Since December 15, 2026, it also
  starts the WAL syncer under `BackgroundMode::Threads`, as "The syncer thread" describes.
- **Options:** `StorageOptions` has `limits` and `memtable_bytes` from M3.3, `target_file_bytes`,
  `l1_target_bytes`, `l0_compaction_trigger`, `compaction_threads`, and `background` from M4.1,
  `max_immutable_memtables`, `l0_slowdown`, `l0_stop`, and `stall_timeout` from M4.2, and
  `block_cache_bytes` and `max_open_files` from M4.3, with the defaults "Options" lists. It is
  `#[non_exhaustive]`, so later tasks add the rest of "Options" without breaking callers.
- **Batches and limits:** `append` and `write` take the `WriteBatch` by value. `append` refuses an
  empty batch, an `Interval` of zero, and any key or value longer than `StorageOptions::limits`
  allows, before it writes anything. A batch carries the limits it was made with, which can be
  larger than the engine's, and replay reads the WAL under the engine's: a commit it would refuse
  would keep the database from opening.
- **Snapshots:** a `Snapshot` holds a sequence number, which `sequence()` returns. Since M3.6 it
  also pins the memtables and the `Version`, the list of live SST files, as "Reads and iterators"
  describes. Since M4.1 it also enters its sequence number in the snapshot list that compactions
  read, until it is dropped. Read at a snapshot only through the `Storage` that took it.
- **Flushing:** `flush` switches to a new memtable and WAL segment if the active memtable holds
  anything, then waits until the flush thread has written every memtable switched out so far to a
  level-0 SST file, recorded it in the manifest, and deleted the WAL segments it made obsolete.
  Only the flush thread flushes, so a failed flush is reported once: `flush` returns the error that
  stopped the thread to the first caller that waits after it, and `Halted` to every later one.
  Under `BackgroundMode::Inline` there is no flush thread: `flush`, and each `append`, flush on the
  caller's thread and then run every compaction that is due, and return a failure of either.
- **Compacting a range:** `compact_range` flushes, then merges every file that may hold a key of
  the range down into one level, and rewrites the files of that level, as "Compaction" describes.
- **Compaction filters:** `add_compaction_filter(prefix, dropped_at)` says that the commit ending
  at `dropped_at` dropped every key under `prefix`, as the user chose on December 14, 2026, over a
  callback that decides each version, because a dropped keyspace is a prefix (ADR-0012) and a
  prefix lets a compaction delete a whole file unread. It replaces the filter for `prefix`, if
  there was one, and `remove_compaction_filter` returns whether there was. Filters live in memory
  only, so `softshell-txn` will register them again after each open, from M5.2.
- **Closing:** `close(self)` stops the flush thread once it finishes the flush it is running, and
  each compaction thread once it finishes the compaction it is running, then the WAL syncer
  thread, then syncs the WAL, so every commit appended is durable under every policy, deletes the
  files compactions replaced that no snapshot still pins, and releases `LOCK`. Memtables left
  unflushed are in the WAL, and the next open flushes them. Dropping a `Storage` does the same,
  and logs an error it can't return. A `CommitTicket` still waiting when it closes is served by
  that final sync.

## Internal keys and sequence numbers

Built in M3.1 as described here, in the `key` module. Every version of every key is stored as an
internal key:

```text
internal_key = user_key ++ trailer
trailer      = 8 bytes, big-endian, bitwise NOT of ((sequence << 8) | kind)
kind         = 0x01 put, 0x00 delete
```

- A sequence number is a 56-bit counter that the commit step assigns, one per operation, in
  commit order. Inverting the trailer makes newer versions of one user key sort first.
- A delete writes a tombstone: a version that says "this key is gone as of this sequence number".
  Older versions stay on disk until compaction drops them.
- A snapshot is a sequence number. Reading at a snapshot returns, for each user key, the newest
  version whose sequence number is at or below it, and treats a tombstone as "not found".
- Within one batch, a later operation on the same key wins, because it gets the higher sequence
  number.

```rust
// softshell_storage::key
pub struct Sequence(/* a u64, at most Sequence::MAX */);
impl Sequence {
    pub const ZERO: Sequence;
    pub const MAX: Sequence; // 2^56 − 1
    pub const fn new(value: u64) -> Option<Sequence>; // None past MAX
    pub const fn get(self) -> u64;
    pub const fn checked_add(self, n: u64) -> Option<Sequence>;
}

pub enum ValueKind { Delete = 0, Put = 1 }

pub struct InternalKey { /* user_key ++ trailer */ }
impl InternalKey {
    pub fn new(user_key: &[u8], sequence: Sequence, kind: ValueKind) -> InternalKey;
    pub fn as_bytes(&self) -> &[u8];
    pub fn user_key(&self) -> &[u8];
    pub fn sequence(&self) -> Sequence;
    pub fn kind(&self) -> ValueKind;
}
impl Ord for InternalKey { /* the user key, then the trailer */ }
```

The code settles what the design above left open:

- **The range:** `Sequence::MAX` is 2^56 − 1, the largest number the trailer holds. No operation
  gets `Sequence::ZERO`: it is the sequence number of a database with no commits, so the first
  operation is 1.
- **The order:** internal keys compare by user key, then by trailer bytes. Comparing whole encoded
  keys byte by byte would be wrong when one user key is a prefix of another. For example, the
  trailer of `a` at sequence 1 starts with `0xFF`, so `a` followed by its trailer would sort after
  `ab`.
- **Parsing:** reading an internal key back from bytes, with its checks, comes with the SST reader
  in M3.4.

## Sync policies and the meaning of durable

Built in M3.3 as described here, in the `commit` module. Every commit has a durability point. The
commit becomes visible to new readers, and `CommitTicket::wait` returns, only when that commit and
every earlier commit have reached theirs, so visibility always advances in commit order.

| Policy | Durability point | Survives a process crash | Survives a power loss |
| :- | :- | :- | :- |
| `Always` (the default) | A WAL sync that covers the commit's record returns success | Yes | Yes |
| `Interval(d)` | The commit's record is written to the WAL file; a syncer thread syncs at least every `d` | Yes | Commits from the last `d` may be lost |
| `Never` | The commit's record is written to the WAL file; syncs happen at segment switches, flushes, and close, and under `BackgroundMode::Threads` once 1 MiB of commits is unsynced | Yes | Any commit since the last sync may be lost |

- "Written to the WAL file" means the `write` call has returned, so the bytes are in the OS. The
  engine keeps no WAL bytes in its own buffers past a commit's append.
- A WAL sync uses `sync_data`. On macOS and Windows the standard library turns it into a full
  flush (`docs/03-platforms.md`); M1.3 and M1.4 verify this.
- Under every policy, recovery restores a prefix of the commit order: if commit `n` survives, every
  commit before it survives too, because the WAL is replayed in order and stops at the first torn
  record.
- `Interval` and `Never` trade the power-loss guarantee for throughput. The caller chooses them;
  the crash tests check each policy against its row of this table.

The code settles what the table left open:

- **A policy per commit:** `append` and `write` take the policy with each commit, so `SyncPolicy`
  has no `Default` here. The `sync` row in "Options" is the default the facade applies.
- **No default interval:** every `Interval` names its `Duration`, as the user chose on December 5,
  2026, and an interval of zero is refused with `InvalidInput::ZeroInterval`.
- **The syncer thread:** the first `Interval` commit starts it, named `softshell-wal-syncer`. If
  the OS can't start it, that commit fails with `Thread` before anything is written. The thread
  sleeps until the soonest due time among the `Interval` commits not yet synced, where a commit's
  due time is when it was appended plus its interval, and then syncs. Any sync that covers the last
  `Interval` commit clears the due time. An interval too long for `Instant::checked_add` sets no
  due time, so that commit is synced only by another commit's sync or by close. `close` stops
  the thread and joins it.
- **Syncs by bytes:** since December 15, 2026, under `BackgroundMode::Threads`, `open` starts the
  syncer thread too, and fails with `Thread` if it can't. The thread also syncs whenever the
  commits appended since the last successful sync fill 1 MiB of the WAL (`BYTES_PER_SYNC` in
  `commit.rs`), whatever their policies. The user chose this after M4.5's benchmarks showed
  switches syncing about 64 MiB on the committing thread, which took seconds on the reference
  machine. A switch still syncs the old segment before it creates the new one, because recovery
  reads a torn tail only in the newest segment; the background syncs leave it only what was
  appended since the syncer's last sync. That is about 1 MiB while the disk keeps up with the
  WAL, and more when it doesn't. Under `BackgroundMode::Inline`, nothing syncs by bytes, so the
  crash tests' sync points stay in a fixed order.

## Write batches and the WAL

Built in M3.1 as described here, in the `batch` and `wal` modules. A `WriteBatch` holds puts and
deletes in order. Its encoded size is bounded by
`max_batch_bytes`, which `softshell-txn` sets from its transaction size limit.

The WAL is a sequence of numbered segment files, `NNNNNN.wal`, written with the record framing from
M2.4: 32 KiB blocks of fragments, each with a masked CRC-32C, so a torn write damages only the
records it touched. Masking scrambles a stored CRC so that a CRC computed over bytes that contain
CRCs stays strong.

```text
segment     := header_record batch_record*
header      := magic "SWAL" (4 bytes), format version u32 LE (1),
               database ID (16 bytes, from IDENTITY), segment number u64 LE
batch       := first sequence u64 LE, operation count u32 LE, operation*
operation   := kind u8, key length varint, key, [value length varint, value]   ; value for puts only
```

- The reader checks the header's magic, version, and database ID, so a segment copied from another
  database is rejected instead of replayed.
- The operation count must fit in the bytes that remain, at two bytes per operation at least, and
  every length is checked against `Limits::max_key_bytes`, `Limits::max_document_bytes`, and the
  bytes that remain before anything is allocated (ADR-0017).

```rust
// softshell_storage::batch
pub const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024; // the framing's largest record

pub enum Op<'a> { Put { key: &'a [u8], value: &'a [u8] }, Delete { key: &'a [u8] } }

pub struct WriteBatch { /* the operations, encoded, and the batch's bounds */ }
impl WriteBatch {
    pub fn new(max_bytes: usize, limits: &Limits) -> WriteBatch;
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StorageError>;
    pub fn delete(&mut self, key: &[u8]) -> Result<(), StorageError>;
    pub fn push(&mut self, op: Op<'_>) -> Result<(), StorageError>;
    pub fn len(&self) -> usize;
    pub const fn encoded_len(&self) -> usize;
    pub fn iter(&self) -> Ops<'_>; // each Op, in order
    pub const fn last_sequence(&self, first: Sequence) -> Option<Sequence>;
    pub fn encode(&self, first: Sequence) -> Result<Vec<u8>, StorageError>;
    pub fn decode(record: &[u8], limits: &Limits) -> Result<(Sequence, WriteBatch), BatchError>;
}

// softshell_storage::wal
pub const MAGIC: [u8; 4] = *b"SWAL";
pub const VERSION: u32 = 1;
pub fn segment_name(number: u64) -> String; // "000042.wal"

pub struct SegmentHeader { pub database: Id, pub number: u64 }

pub struct SegmentWriter { /* the open file, and where the next record starts */ }
impl SegmentWriter {
    pub fn create(vfs: &dyn Vfs, dir: &Path, header: SegmentHeader) -> Result<SegmentWriter, StorageError>;
    pub fn append(&mut self, first: Sequence, batch: &WriteBatch) -> Result<(), StorageError>;
    pub fn sync(&mut self) -> Result<(), StorageError>;
}

pub struct TornTail { pub segment: u64, pub offset: u64, pub bytes: u64 }

pub struct Replayer { /* the database's ID, the limits, and the last sequence number */ }
impl Replayer {
    pub const fn new(database: Id, after: Sequence, limits: Limits) -> Replayer;
    pub fn replay(
        &mut self,
        vfs: &dyn Vfs,
        dir: &Path,
        segments: &BTreeSet<u64>,
        apply: impl FnMut(Sequence, WriteBatch) -> Result<(), StorageError>,
    ) -> Result<Option<TornTail>, StorageError>;
    /// One segment's bytes, already read, at `position` among the segments.
    pub fn read_segment(
        &mut self,
        path: &Path,
        number: u64,
        bytes: &[u8],
        position: FilePosition,
        apply: impl FnMut(Sequence, WriteBatch) -> Result<(), StorageError>,
    ) -> Result<Option<TornTail>, StorageError>;
    pub const fn last_sequence(&self) -> Sequence;
}
```

The code settles what the design above left open:

- **The header:** it is 32 bytes, and the database ID is its 16 big-endian bytes. The reader checks
  the magic, then the version, then the length, so a later version's header, which may be longer,
  reports its version rather than a malformed header.
- **Each batch is checked whole:** a batch has at least one operation, its first sequence number
  is at least 1, and its last is at most `Sequence::MAX`. No bytes may follow the last operation.
  The writing side refuses what the reader would reject: `WriteBatch` refuses an operation that
  would put a key, a value, or the whole batch over its bounds, and leaves the batch as it was;
  `encode` refuses an empty batch and numbers out of range.
- **A batch keeps its encoding:** a `WriteBatch` holds its operations as their encoded bytes, so
  decoding a record copies its bytes once, and a decoded batch takes as much memory as its record.
- **Replay checks the order:** a `Replayer` starts after `after`, the manifest's `last_sequence`,
  which M3.5 passes. Each batch must start right after the one before it, across segments too, so
  a lost, repeated, or reordered batch is `SequenceGap` corruption, never a silent gap. Segment
  numbers don't have to be consecutive. `SegmentWriter::append` refuses a gap within its own
  segment with `InvalidInput::SequenceGap`.
- **Torn tails:** replay reads the newest segment as `FilePosition::Last` and every other one as
  `Earlier`. Damage that the framing calls a torn tail ends replay with a `TornTail`, logged at
  `warn`, and the caller must start a new segment rather than append after it. An empty newest
  segment, which a crash right after `SegmentWriter::create` leaves, is a torn tail of 0 bytes. An
  empty earlier segment is `MissingHeader` corruption.
- **A new segment's name is durable:** `SegmentWriter::create` writes the header and syncs the
  directory, so the file survives a crash before the first batch in it is synced. `append` writes
  each record in one call and keeps no bytes back. After a failed `append` or `sync`, the caller
  halts writes (ADR-0011); the writer doesn't halt itself, which M3.3's commit path does.
- **Limits are not corruption:** a key or value over the replayer's limits is `StorageError::Limit`
  with the file and the record's offset, because the bytes may be intact and only the limits too
  small.
- **Memory:** replay reads one segment into memory at a time, whole.

A segment that doesn't belong here fails with `StorageError::Corruption` at offset 0 and one of
these details. A segment of a later version is corruption too, because `StorageError` has no kind
of its own for it, and the detail names the version.

| The segment | `detail` |
| :- | :- |
| Doesn't start with `SWAL` | `BadMagic { format: Format::Wal }` |
| Has a format version other than 1 | `UnsupportedVersion { format: Format::Wal, found }` |
| Has a header record that ends early or runs long | `MalformedHeader(CoreError)` |
| Belongs to another database | `ForeignDatabase { expected, found }` |
| Has a number other than its file name's | `WrongSegment { expected, found }` |
| Is empty, and isn't the newest | `MissingHeader` |

A batch record that doesn't decode is `Corruption` at the record's offset with
`Batch(BatchError)`, and one that doesn't start right after the batch before it with
`SequenceGap { expected, found }`.

## The memtable

Built in M3.2 as described here, in the `memtable` module. M3.5 builds the switch to a new
memtable, with flushing; the user moved it there from M3.3 on December 5, 2026.
The memtable is a persistent B-tree of internal keys (ADR-0009). An insert copies the nodes on the
path from the root to the changed leaf and shares every other node through `Arc`, so a snapshot of
the memtable is one `Arc` clone of its root, and a reader keeps a stable view while the writer goes
on.

- Each node holds up to 32 entries. An insert allocates at most one node per level of the tree,
  plus one more when a node splits.
- The memtable counts the bytes of its keys and values. When the count passes `memtable_bytes`, it
  becomes immutable: a new memtable and a new WAL segment start, and the flush thread is signaled.
  The old segment is synced before the first commit in the new segment can become visible.

```rust
// softshell_storage::memtable
#[derive(Clone)] // a clone is a snapshot
pub struct MemTable { /* … */ }
impl MemTable {
    pub fn new() -> MemTable;
    /// Adds the versions `batch` writes, numbered from `first`; returns the last number.
    pub fn apply(&mut self, first: Sequence, batch: &WriteBatch) -> Result<Sequence, StorageError>;
    /// The newest version of `user_key` at or below `at`: a value or a tombstone.
    pub fn get(&self, user_key: &[u8], at: Sequence) -> Option<Entry<'_>>;
    /// Every version of the user keys in the range, by user key then newest first; double-ended.
    pub fn range<R: RangeBounds<[u8]>>(&self, user_keys: R) -> Iter<'_>;
    pub fn iter(&self) -> Iter<'_>;
    pub fn len(&self) -> usize;
    pub fn data_bytes(&self) -> usize;
    pub fn last_sequence(&self) -> Sequence;
}
impl<'a> Entry<'a> {
    pub fn key(&self) -> &'a InternalKey;
    pub fn user_key(&self) -> &'a [u8];
    pub fn sequence(&self) -> Sequence;
    pub fn kind(&self) -> ValueKind;
    pub fn value(&self) -> Option<&'a [u8]>; // None for a tombstone
}
```

The code settles what the design above left open:

- **The tree:** a B+tree. Leaves hold the versions. A branch holds its children and, for each child
  after the first, the first version under it, which steers a search. A node that passes 32 entries
  splits into 16 and 17, and the memtable never removes a version, so every node but the root holds
  at least 16.
- **What an insert copies:** `Arc::make_mut` copies a node only when a snapshot shares it, and
  changes it in place otherwise. So an insert while a snapshot is held creates one node for each
  level the tree had, plus one for each node it adds by splitting: a split node's new half, or a new
  root. With no snapshot held, it creates only the nodes it adds. Within one batch, a later insert
  changes in place the nodes that an earlier insert copied, and copies only the shared nodes left
  on its own path. Versions share their key and value bytes through an `Arc`, so copying a leaf copies at
  most 32 pointers, never the data.
- **Counting nodes:** since M4.3, under the `dev` feature, the memtable counts the nodes its inserts
  create, copies and added nodes alike, by comparing each node's address before and after
  `Arc::make_mut`. `MemTable::node_counts` reports that count with the tree's node count and depth.
  Without the feature, the counter holds nothing and counts nothing.
- **Sequence order:** `apply` takes batches in sequence-number order only. A batch must start after
  the last number the memtable holds, or it is refused with `InvalidInput::SequenceNotAfter`; a gap
  is allowed. So no two versions in a memtable have the same internal key. An empty batch, or
  numbers out of range, are refused as `WriteBatch::encode` refuses them, and a refused batch
  changes nothing.
- **The count:** `data_bytes` adds each version's internal key, its user key plus the 8-byte
  trailer, and a put's value. A tombstone of an empty key still counts 8 bytes, so a stream of them
  fills a memtable too. The tree's own nodes aren't counted. Comparing the count with
  `memtable_bytes` is the write path's job, from M3.5.
- **Reads:** `get` returns a tombstone as a version, because it means the key is gone and older
  sources must not be searched. `range` returns every version, whatever its sequence number; the
  merging iterator, from M3.6, skips the versions a snapshot can't see.

## The write path

Built in M3.3, in the `commit` module, as described here except where the notes below say
otherwise; [`docs/01-architecture.md`](../01-architecture.md#the-write-path) draws it.

1. Under the commit queue mutex, `append` assigns sequence numbers, encodes the batch, writes it to
   the active WAL segment, inserts it into the active memtable, and publishes the new memtable root
   to the writer view. It then releases the mutex and returns a `CommitTicket`.
2. Under `Always`, the first waiting ticket whose commit isn't synced yet becomes the group-commit
   leader: it records the last appended sequence number, calls `sync_data` once, and on success
   marks every commit up to that number as synced and wakes the other waiters. This is group
   commit: one sync for every commit waiting on it.
3. The visible sequence number advances, in commit order, past each commit that reached its
   durability point.

The code settles what the steps above left open:

- **Sequence numbers:** the first commit's first operation gets 1, and a batch of n operations
  takes n consecutive numbers. A batch that doesn't fit at or below `Sequence::MAX` is refused with
  `InvalidInput::SequenceOutOfRange` before anything is written.
- **Two locks:** the commit queue mutex guards the WAL writer and the memtable. A second mutex
  guards the commit progress: the last sequence number appended, synced, and visible, the commits
  waiting, and the handle that syncs. Code that takes both takes the queue first. The queue mutex
  is held across the WAL append, which keeps the WAL in commit order, and no mutex is held across a
  sync.
- **Two WAL handles:** the `SegmentWriter` appends through one handle, and the leader syncs
  through a second, opened on the same segment with `Vfs::open_append`, so appends go on while a
  sync runs. The `Vfs` contract makes this safe: a sync makes every byte appended to the file
  durable, through any handle ([`platform.md`](platform.md)). The leader takes the sync handle out
  of the commit progress while it syncs, so at most one sync runs at a time.
- **Who leads:** any waiting ticket whose commit isn't visible yet, and that finds no sync running,
  leads one, whatever its own policy. So a `Never` commit waiting behind an `Always` commit whose
  ticket was dropped still gets the sync it needs. A sync covers every commit appended when it
  starts, and a sync that ends after a later one never moves the synced number back.
- **The writer view:** `writer_view` is the last sequence number appended, and `snapshot` the
  visible one. Since M3.6, `append` publishes a clone of the active memtable to readers after it
  applies the batch and before it registers the commit, as "Reads and iterators" describes.
- **Switching memtables:** M3.3 never switched the memtable or the segment; M3.5 builds the
  switch. Once the active memtable holds data and its `data_bytes` reaches `memtable_bytes`, the
  next `append` switches before it writes, under the commit queue's lock. It waits for any running
  sync, syncs the old segment, creates the next segment with the next file number, and only then
  puts in the new segment's sync handle, so a sync always covers every commit appended before it
  started. It queues the full memtable for the flush thread. Commits wait while the switch syncs;
  since December 15, 2026, that sync covers only what the syncer's syncs by bytes haven't.
  `memtable_bytes` of 0 switches before every commit. A failed sync or create halts writes.
- **Backpressure:** since M4.2, under `BackgroundMode::Threads`, `append` applies the rules of
  "Backpressure" under the commit queue's lock, before the switch and the WAL append, so at most
  `max_immutable_memtables` memtables wait for the flush thread, besides the ones `flush` queues.

## Halting on a failed write or sync

Built for the WAL in M3.3. M3.5 builds it for the manifest and flushes, and M4.1 for compaction.

When a write or sync of the WAL or the manifest fails, the engine never retries it: on Linux a
failed sync can leave pages marked clean, so a retry may report success for data that never
reached the disk (ADR-0011). The commit that hit the failure returns `Io`. From then on:

- every later write, including commits already waiting, returns `Halted`;
- flushes and compactions stop;
- reads keep working;
- reopening the database recovers from the WAL.

A failed write or sync of an SST during a flush or a compaction halts writes the same way. The
half-written file is in `tmp/`, nothing references it, and the next open removes it.

In M3.3, a failed WAL append returns `Io` to the commit that hit it, and a failed sync returns `Io`
to the ticket that led it. Every ticket waiting then, and every later `append`, returns `Halted`,
under every policy. A mutex poisoned by a panic on another thread halts writes the same way.
`snapshot` and `writer_view` keep working, and `close` returns `Halted` without syncing.

In M3.5, a failed write or sync of an SST file, the manifest, or `CURRENT` stops the flush thread
and halts writes: the next `append` returns `Halted`, and `flush` returns the failure as "The
public interface" says. The edit is checked against a copy of the version set before it is
appended, so the manifest never holds an edit that replay would reject. Reopening recovers every
synced commit from the WAL; `halt_on_flush_error` checks it.

In M4.1, any failure of a compaction halts writes the same way: a failed read of an input, which
may be `Corruption`, or a failed write or sync of a new SST file, the manifest, or `CURRENT`. Once
a manifest write or rotation fails, the tree appends no other edit, from a flush or a compaction.
`compact_range`, and under `BackgroundMode::Inline` the `append` or `flush` whose work failed,
returns the error. A compaction thread logs it at `error`, and the next write returns `Halted`.
The files it held are released, the new files it wrote are in `tmp/` or in no version, and the
next open deletes them. `halt_on_compaction_error`, `halt_on_an_inline_compaction_error`, and
`a_failed_background_compaction_halts_writes` check it.

## SST files

Built in M3.4 as described here, in the `sst` and `bloom` modules, as format version 1. Files are
written to `tmp/NNNNNN.sst`, synced, renamed into the database directory, and the directory is
synced; only then may a version edit name them. M3.5 builds the version edits.

```text
[data block 0] … [data block n]
[filter block]        bloom filter over the file's user keys
[properties block]    entry count, smallest and largest key, sequence range, raw and stored sizes
[metaindex block]     "filter" → handle, "properties" → handle
[index block]         the last internal key of each data block → its handle
[footer, 52 bytes]    metaindex handle and index handle (each padded to 20 bytes),
                      format version u32 LE (1), masked CRC-32C of the 44 bytes before it,
                      magic "SSST"
```

- A data block holds about `block_bytes` (4 KiB by default) of internal keys and values before
  compression. Each entry is `shared prefix length varint, unshared length varint, value length
  varint, unshared key bytes, value`. Every 16th entry is a restart point, with a shared length of
  0, so a reader can binary-search the block. The block ends with the restart offsets (`u32` LE
  each) and their count.
- Every block ends with a 5-byte trailer: the compression type (0 none, 1 SLZ from M2.3) and the
  masked CRC-32C of the block and the type. A block is stored compressed only when SLZ saves at
  least 12.5%.
- A block handle is a varint offset and a varint size. A reader checks that each handle lies
  inside the file and that its size is at most `Limits::max_decompressed_bytes` before reading it.
- A bloom filter is a bit array that answers "definitely not in this file" or "maybe in this
  file". It uses 10 bits per key and 7 probes: with `h = mix64(fnv1a64(user_key))`, where `mix64`
  is SplitMix64's finalizer, probe `i` is `(low32(h) + i × high32(h)) mod m`. The hash is part of
  the format, and changing it is a format change.

The code settles what the format above left open:

- **One encoding per file:** an entry's shared prefix length is always the longest prefix its key
  shares with the key before it, and 0 at a restart point. The restart offsets are exactly the
  offsets of entries 0, 16, 32, and so on. So the same entries always give the same bytes, and a
  reader rejects any other encoding with `BadPrefix` or `BadRestarts`.
- **Keys:** data and index blocks hold internal keys, in internal-key order; the metaindex holds
  `filter` and `properties`, in byte order. A tombstone's value is empty. Each data block's index
  key is the block's last internal key.
- **Compression:** the 12.5% rule covers every block: the filter, properties, metaindex, and index
  blocks too. A block is stored compressed when its SLZ stream, times 8, is at most its own length
  times 7.
- **The filter:** the filter block is the bit array alone, `m = 8 × ⌈max(10n, 64) / 8⌉` bits for
  `n` distinct user keys. Bit `b` is bit `b mod 8` of byte `b / 8`, counting from the least
  significant bit.
- **The properties block:** the entry count, the smallest and largest sequence numbers, and the
  data blocks' raw and stored sizes, as varints, then the smallest and largest internal keys, each
  as a varint length and its bytes.
- **The layout:** the blocks follow one another from offset 0 to the footer, with no gap and no
  overlap, in the order the format shows. `Table::open` reads the footer first. It then checks
  each handle before reading its block: that the block, with its trailer, sits where the layout
  puts it (`Misplaced`) and ends before the block after it (`OutOfBounds`), and that its size is
  at most `Limits::max_decompressed_bytes` (a `Limit` error). So it checks the index and
  metaindex handles, then reads the metaindex; checks the properties and filter handles, then
  reads the index; and checks every data block's handle before it reads the filter and the
  properties. Data blocks are read when a lookup or an iterator reaches them.
- **Checks at open:** the properties must agree with the rest of the file. There must be at least
  one entry, and one for each data block. The largest key must be the index's last key, and the
  stored data size must be the filter block's offset. The smallest key must not come after the
  largest, and both keys' sequence numbers must lie within the sequence range. The entry count, the smallest key, the raw size, and the sequence range
  can't be checked without reading every block, and M4.4's `check()` reads them all. Each data
  block read must end with its index key and start after the index key before it
  (`IndexMismatch`).
- **Errors:** damage is `StorageError::Corruption` with the file, an offset, and
  `CorruptionDetail::Sst`, or `BadMagic` and `UnsupportedVersion` with `Format::Sst`. The offset is
  the footer's for the footer and its two handles, the metaindex block's for the filter and
  properties handles, the index block's for the data handles, the properties block's for
  `BadProperties`, and the block's own for everything inside a block. A key, value, or block over
  the reader's limits is `StorageError::Limit` with the same file and offset, never corruption.
- **The writer:** `TableWriter::add` takes versions in strictly increasing internal-key order,
  with `None` as a tombstone's value, and refuses any other order with
  `InvalidInput::KeyNotAfter`. It ends a data block once the block reaches `block_bytes`, and
  earlier if the next entry would push it past `max_decompressed_bytes`, so every block it writes
  is one a reader with the same limits accepts. `finish` refuses a table with no entries with
  `InvalidInput::EmptyTable`. A writer dropped before `finish`, or one that fails, leaves its file
  in `tmp/`, which M3.5's open removes.
- **The reader:** `Table::get(user_key, at)` asks the filter first, then returns the newest version
  of the key at or below sequence number `at`, a tombstone included. `Table::range` and
  `Table::iter` return every version in internal-key order, from either end, and an iterator ends
  after the first error it returns.

## The manifest, `CURRENT`, and `IDENTITY`

Built in M3.5 as described here, in the `manifest` and `version` modules, as format version 1 of
the manifest, `CURRENT`, and `IDENTITY`, except where the notes below say otherwise. A version is
the set of live SST files at each level. The
manifest is a log of version edits, framed like the WAL, whose first record is a header with the
magic `SMAN`, the format version, and the database ID.

| Field of a version edit | Meaning |
| :- | :- |
| `log_number` | WAL segments numbered below it are no longer needed |
| `next_file_number` | The next number for any new file |
| `last_sequence` | The highest sequence number in any SST |
| `add_file` | Level, file number, size, smallest and largest internal key, and sequence range |
| `delete_file` | Level and file number |
| `formats` | The format version of every file type this database writes, keycode's included |

- `CURRENT` names the live manifest. It holds three lines of ASCII: `softshell CURRENT 1`, the
  manifest's file name, and `crc32c=` followed by eight hex digits over the first two lines. It is
  replaced by writing a new file in `tmp/`, syncing it, renaming it over `CURRENT`, and syncing the
  directory.
- `IDENTITY` holds the magic `SIDN`, the format version, the 128-bit database ID, and a masked
  CRC-32C. It is written once, when the database is created.
- `LOCK` holds no data and is never read, so it has no format; the engine locks it with
  `File::try_lock` for as long as the database is open.
- When the manifest passes 64 MiB, the engine writes a new one that starts with a full snapshot of
  the current version, syncs it, and switches `CURRENT` to it.

The code settles what the design above left open:

- **The edit's layout:** the header record is the magic, the version as a `u32` LE, and the 16-byte
  ID, 24 bytes. An edit is a sequence of fields, each a tag byte and its payload: 1 `log_number`,
  2 `next_file_number`, and 3 `last_sequence`, each a varint; 4 `formats`, a count and then each
  format's tag and version; 5 `delete_file`, a level byte and a varint file number; and 6
  `add_file`, the level, the file number, the size, the smallest and largest sequence numbers, and
  the two internal keys, each with a varint length. Fields 1–4 appear at most once, formats in tag
  order, and files by level then number, so an edit has one encoding. The module docs give the
  grammar.
- **What replay checks:** an empty edit, an unknown tag or format, a field out of order, a level
  past 6, a key shorter than its trailer, or a file whose keys fall outside its sequence range is
  `Corruption` with `CorruptionDetail::Manifest`, at the record's offset. So is an edit that doesn't
  apply: a deleted file that isn't live, an added file that already is, a file past
  `last_sequence`, or files that overlap past level 0. Replay also requires every format recorded
  at the version this build reads, and `log_number`, `next_file_number`, `last_sequence`, and
  `formats` each set by some edit. A key longer than `Limits::max_key_bytes` is `Limit`.
- **Sizes:** a manifest larger than 129 MiB, two rotations' worth plus 1 MiB, is refused with
  `Limit` before it is read, and it is read whole. A snapshot puts the counters, the formats, and
  as many files as fit in 1 MiB in its first edit, and the rest in more edits of at most 1 MiB, so
  no record nears the framing's 64 MiB limit.
- **File numbers:** WAL segments, SST files, and manifests share one counter, `next_file_number`. A
  new database takes 1 for its first segment and 2 for its manifest. Each open writes a new
  manifest, so the engine only ever appends to a manifest it created, never after a torn tail.
- **`CURRENT`:** the checksum is the plain CRC-32C of the first two lines, newlines included,
  written as eight lowercase hex digits. The file is at most 128 bytes, and a reader reads at most
  129. The manifest's name is `MANIFEST-` and its number, at least six digits.
- **`IDENTITY`:** 28 bytes: the magic, the version as a `u32` LE, the ID, and the masked CRC-32C of
  those 24 bytes. A reader reads at most 64. An open interrupted after writing it and before
  writing `CURRENT` keeps the ID on the next open.

## Recovery

Built in M3.5, in the `recovery` module, as described here except where the notes below say
otherwise.

1. Lock `LOCK`; if another process holds it, fail with `Locked`. Read `IDENTITY`, or create it on
   the first open.
2. Read `CURRENT`, then replay the manifest it names into a `VersionSet`. A manifest record that
   fails its checksum is corruption and fails the open, except a torn last record, which was never
   synced and is dropped.
3. Replay every WAL segment numbered at or above the manifest's `log_number`, in order, into a
   fresh memtable. A torn tail in the last block of the last segment ends the replay: it is logged
   at `warn` with its offset and size, and a new segment starts. A bad record anywhere else fails
   the open with `Corruption`, naming the segment and the offset. There is no mode that skips
   corrupted records.
4. Flush the recovered memtable to level 0, write and sync a version edit, delete the replayed WAL
   segments, and remove `tmp/` and every SST file the manifest doesn't list, logging each name.

The code settles what the steps above left open:

- **The order:** open empties `tmp/` first. It then flushes the recovered memtable, if it holds
  anything, and writes the new version as the snapshot of a new manifest, with `log_number` past
  every replayed segment, rather than appending an edit to the old one. It points `CURRENT` at the
  new manifest, and only then creates the new WAL segment, so a torn tail is always in the last
  segment that replay reads. Last, it deletes every WAL segment, manifest, and SST file the new
  version doesn't need, logging each at `info`. A file it can't delete fails the open with `Io`.
- **A new database:** a directory with no `CURRENT` is a new database, unless it holds a WAL
  segment or an SST file, which is `Corruption` with `MissingFile` for `CURRENT`. A new database
  keeps an `IDENTITY` that an interrupted first open wrote, or writes one.
- **Missing and foreign files:** a missing `IDENTITY`, manifest, or listed SST file is `Corruption`
  with `MissingFile`. A manifest or WAL segment whose header names another database is
  `ForeignDatabase`.
- **The segment `log_number` names:** its absence is `Corruption` with `MissingFile` when a later
  WAL segment exists. Every segment is created before an edit names it, except the one recovery
  creates after `CURRENT` names its manifest, and a flush syncs its edit before it removes the
  segments the edit makes obsolete. So a crash leaves that segment missing only when it cut
  recovery short, and then no later segment exists and nothing is lost. A later segment means that
  the edit that removed it was synced, and is gone because the manifest was damaged where a torn
  edit would be: replaying without it would drop the commits it flushed, and delete their SST file
  as one the manifest doesn't list. The `corruption` tests of M3.7 found this case on December 14,
  2026.
- **The recovered memtable:** it holds every replayed commit, whatever `memtable_bytes` is, and is
  flushed as one SST file.

## Reads and iterators

Built in M3.6, in the `iter` module and the read half of `db`, as described here except where the
notes below say otherwise.

- `get` looks in the active memtable, the immutable memtables from newest to oldest, the level-0
  files from newest to oldest, and then at most one file per deeper level, found by binary search
  on key ranges. It probes each file's bloom filter before reading any of its data blocks.
- `iter` merges the same sources into one ordered stream, skips versions newer than the snapshot,
  older versions of the same key, and tombstones, and works forward or in reverse. A range or prefix
  bound is pushed down, so files outside it are never opened.
- A read pins the `Version` and the memtables it uses. No file is deleted while a pinned version
  lists it.

The code settles what the list above left open:

- **What a snapshot pins:** the `Snapshot` itself pins the memtables and the `Version`, when it is
  taken, so every read at it sees the same sources, before and after any flush. Readers never take
  the commit queue's lock. Instead, `append` publishes a clone of the active memtable, under the
  memtable publish lock, after it applies the batch and before it registers the commit. A switch
  queues the full memtable and publishes an empty one, both under the version set's lock, and a
  flush installs its file and drops its memtable under that lock too. `snapshot` and `writer_view`
  read their sequence number first, then take the version set's lock and the publish lock, so every
  commit up to that number is in exactly one source they pin.
- **Deleting files:** in M3.6 the engine deleted SST files only when it opened a database, before
  any snapshot existed. Since M4.1, compaction also deletes its input files, once no live `Version`
  lists them, as "Compaction" describes.
- **Ranges:** `KeyRange::all`, `KeyRange::new(start, end)` with any `Bound`s, and
  `KeyRange::prefix(p)`. A prefix range runs from `p` up to, and not including, the first key after
  every key that starts with `p`: `p` with its trailing `0xFF` bytes dropped and one added to its
  last byte, or no end when nothing is left. A file is opened only when the user keys of its
  smallest and largest internal keys, as the manifest records them, overlap the range.
- **Sources and the merge:** each memtable and each level-0 file is a source, and each deeper level
  is one source that opens its files one at a time, as the walk reaches them. The merge compares the
  next version of every source and takes the smallest internal key, or the largest in reverse; on a
  tie, the newer source's. Each step scans every source, so it takes time linear in their number.
  Compaction (M4.1) brings level 0 back under `l0_compaction_trigger` files whenever it keeps up,
  and backpressure (M4.2) stops commits at `l0_stop` files when it doesn't. With the default
  options, a read has about 21 sources: up to three memtables, about 12 level-0 files (`l0_stop`,
  plus one for each memtable already queued when commits stopped), and six deeper levels. Going
  forward, a key's versions come newest first, and the first at or below the snapshot decides the
  key. In reverse they come oldest first, so the walk reads every version of a key and takes the
  last one at or below the snapshot.
- **Items and errors:** each item is `Result<(Vec<u8>, Vec<u8>), StorageError>`, the key and value
  copied out. `iter` reads the first version of every source before it returns, so an error opening
  or reading a file then is its error. A later one is an item, after which the iterator returns
  `None`. `StorageIter` borrows the `Storage` and the `Snapshot`.
- **The caches:** in M3.6, each read opened each SST file it reached with `Table::open`, which
  reads the file's footer, index, filter, and properties blocks. Since M4.3, a read takes the
  file's reader from the table cache, and each data block from the block cache, and reads the file
  only on a miss, as "Caches" describes.

## Compaction

Built in M4.1, in the `compaction` module, the tree, and the threads in `commit`, as described here
except where the notes after the list say otherwise.

- **Levels:** level 0 holds flushed memtables, whose key ranges may overlap. Levels 1–6 each hold
  files whose key ranges don't overlap. Level 1 targets 256 MiB, and each deeper level 10 times the
  level above.
- **Score:** level 0 scores its file count over `l0_compaction_trigger`; every other level scores
  its bytes over its target. The highest score above 1 is compacted first.
- **Picking:** a level-0 compaction takes every overlapping level-0 file and the overlapping
  level-1 files. A deeper compaction takes the next file after the level's round-robin cursor and
  the overlapping files one level down.
- **Merging:** inputs are merged in internal-key order. Outputs split at `target_file_bytes`, and
  only between two different user keys, so one user key's versions never span two files of a
  level.
- **Dropping versions:** a version is dropped when a newer version of the same user key exists and
  no live snapshot lies between the two. A tombstone is dropped when no deeper level can hold an
  older version of its key and no snapshot needs it.
- **Compaction filters:** a filter registered for a key prefix may drop versions older than every
  live snapshot. `softshell-txn` will register one per dropped keyspace from M5.2 (ADR-0012,
  keyspaces are prefixes). A file whose whole key range lies under such a prefix is removed by a version edit
  without being read.
- **Installing:** outputs are synced and renamed into place, then one version edit adds the outputs
  and deletes the inputs. Input files are deleted from disk once no live `Version` lists them.
- **Threads:** one flush thread and `compaction_threads` compaction threads. Two compactions never
  share a file. With `BackgroundMode::Inline`, flushes and compactions run on the committing
  thread right after its commit instead, which makes runs repeatable for the operation-count
  tests and suits single-threaded embedders.

The code settles what the list above left open:

- **When a level is due:** a level is due once its score reaches 1, not only above it, so the
  default `l0_compaction_trigger` of 4 compacts at the fourth level-0 file. On equal scores the
  upper level goes first. Level 6 has no level below it, so no score compacts it; only
  `compact_range` rewrites its files, and a filter can delete them whole. A level's target saturates at `u64::MAX`.
- **Picking level 0:** the compaction starts from the oldest level-0 file, adds every level-0 file
  that overlaps the range taken so far until none is left, then the level-1 files that overlap
  that range. No level-0 file left behind then overlaps what the merge writes, so a read that
  finds a key in one finds a newer version than the merge holds. Only one level-0 compaction runs
  at a time: none is picked while any level-0 file is busy.
- **Picking deeper levels:** the cursor is the largest user key of the file the level picked last,
  kept in memory, so a reopen starts at the level's first file. The pick takes the first file
  after the cursor, wrapping around, that isn't busy and whose next-level files aren't either.
- **Which versions a merge keeps:** the views are the visible sequence number and every live
  snapshot's. A version newer than the visible sequence number is kept, because only the writer
  view sees it. Otherwise, it is dropped when the newer version of its key before it in the merge
  is seen by the same views, that is, no view lies at or past it and below that newer version. A
  tombstone is dropped when every view sees it and no file of a level below the output level holds
  its key. A version under a filter's prefix is dropped when it is older than the filter's
  `dropped_at` and every view is at `dropped_at` or later. A snapshot pins the files it reads, so it
  would read the same without these versions in the new files; keeping them follows the rule above
  and costs space only while the snapshot lives.
- **Output files:** a new user key starts a new file once the file being written has written
  `target_file_bytes` bytes to disk; the block still in memory doesn't count. With 0, each new user
  key starts a new file.
- **Filters and whole files:** before any scored compaction, a version edit deletes every file
  whose user keys all lie under one filter's prefix and whose versions are all older than its
  `dropped_at`, once every view is at `dropped_at` or later. A merge also skips such a file
  unread, and deletes it with its other inputs.
- **`compact_range`:** it flushes, then finds the deepest level holding a file that overlaps the
  range, or level 1 when only level 0 does. It merges level 0 into level 1, then each level into
  the one below, down to that level, each time taking every file of the level that overlaps the
  range and the overlapping files below. Then it rewrites, one compaction per file, each file of
  that level in the range that these merges didn't write. A rewrite writes new files of the same
  level, within the old file's key range, so they overlap nothing else of it. Without that step a
  dropped prefix's keys in a file of the deepest level, beside other keys, would stay forever.
  It waits while another compaction holds a file it needs.
- **Busy files and installs:** the tree keeps the set of files that running compactions hold, and
  a pick takes no busy file. One version edit deletes the inputs, adds the new files to the output
  level, and records the next file number; it is checked against a copy of the version set, then
  appended under the flush lock, then installed.
- **Deleting replaced files:** each input goes on a list with a weak reference to its metadata.
  After each flush or compaction install, after inline work, and at close, every file on the list
  that no `Version` holds any more is deleted. A file a snapshot pins waits for one of those after
  the snapshot is dropped, or for the next open.
- **Threads:** compaction threads are named `softshell-compact-<n>`. They wait on a condition
  variable that each flush or compaction that ends and each filter added wakes, pick a compaction
  under the version set's lock, and run it with no lock held. A halt or a close wakes them, and
  they exit. With `BackgroundMode::Inline`, `append` and `flush` flush every queued memtable, then
  run due compactions until none is left, then delete the files no version holds, all after
  releasing the commit queue.
- **The snapshot list:** `snapshot` and `writer_view` read their sequence number and enter it in
  a list under the version set's lock, where a compaction reads the list and the visible sequence
  number when it reserves its files. So no compaction misses a snapshot taken while it starts.

## Backpressure

Built in M4.2, in the crate-private `backpressure` module, `commit`, and the tree, as described
here except where the notes after the table say otherwise. Backpressure slows or stops commits
when background work falls behind, so that level 0 and the memtables can't grow without bound.

| Condition | Effect on commits |
| :- | :- |
| Level-0 files ≥ `l0_slowdown` | Each commit is delayed by 1 ms |
| Level-0 files ≥ `l0_stop` | Commits wait until compaction brings the count below `l0_stop` |
| Immutable memtables ≥ `max_immutable_memtables` | Commits wait for a flush |

Each stall's start, end, and cause are logged at `info` and counted in the stats. A stall never
fails a commit by itself. A commit that waits longer than `stall_timeout`, which is off by
default, returns `Stalled`, and a waiting commit returns `Halted` if writes halt meanwhile.

The code settles what the table left open:

- **Where a commit waits:** `append` applies the rules after it checks for a halt and before it
  switches memtables or writes anything, with the commit queue's lock held: first the stop, then
  the slowdown, then, only if the commit must switch memtables, the memtable rule. So one stalled
  commit holds back every commit behind it, and the 1 ms delays add up instead of overlapping,
  so slowed commits run at most about 1,000 a second, from every writer together. `flush` and
  `compact_range` take the same lock, so they wait behind a stalled commit too; neither is held
  back itself.
- **The memtable rule:** a commit waits for a flush only when it must switch memtables while
  `max_immutable_memtables` already wait. A commit that fits the active memtable goes on: the
  bound on memory, `max_immutable_memtables` full memtables plus the active one, holds without
  stopping it. `flush` switches without waiting, then waits for every flush itself.
- **Thresholds below the trigger:** `l0_slowdown` and `l0_stop` below `l0_compaction_trigger` act
  as the trigger. No compaction runs while level 0 holds fewer files, so a stop there would never
  end. A trigger of `NonZeroUsize::MAX`, which holds compaction off, holds this backpressure off
  too.
- **Inline mode:** under `BackgroundMode::Inline`, no rule applies. Each commit runs every flush
  and compaction that is due before it returns, so the work never falls behind, and no other
  thread would end a wait.
- **Waking:** a stopped commit waits on the tree's `compacted` condition variable, which each
  compaction's install and release signal, and a commit waiting for a flush on `flushed`. A halt
  signals both, and a wait checks for a halt before it checks its condition, so no commit goes on
  after a halt it could see. A commit waiting for a flush when the flush thread is gone halts
  writes and returns `Halted`, because nothing will flush the memtables left.
- **The timeout:** `stall_timeout` counts from the call to `append`, so time spent behind another
  stalled commit counts too. A commit that runs out of time returns `Stalled`, writes nothing,
  and leaves writes going on. The 1 ms slowdown always runs to its end.
- **Log lines and counters:** a stall logs its cause, the count, and the threshold when it starts,
  and how many milliseconds it lasted and how it ended when it ends. A slowdown logs once when
  commits start to slow and once when a commit finds level 0 below `l0_slowdown` again.
  `Storage::stats` counts each slowed commit, each stall by its cause when it starts, and the time
  commits spent held back, summed over commits.

## Caches

Built in M4.3 as described here, in the crate-private `cache` module. The block cache saves the read,
checksum, decompression, and entry checks of a data block that a read needs again, and the table
cache saves the five reads that open a file (its footer, then its metaindex, index, filter, and
properties blocks), which every point read and scan did once per file in M3.6.

- **Block cache:** data blocks, after their checksum is verified and they are decompressed, keyed
  by file number and offset. It has 16 shards, each a least-recently-used (LRU) list that evicts
  the block unused for longest, and it charges each block by its size against `block_cache_bytes`.
- **Table cache:** open SST readers with their index and filter blocks, at most `max_open_files`.
  Evicting a reader closes its file handle.

The code settles what the list above left open:

- **Shares and charges:** each shard holds at most `block_cache_bytes / 16`, rounded down, and a
  block is charged the length of its contents after decompression. A block larger than its shard's
  share isn't kept, so the blocks the cache holds never add up to more than `block_cache_bytes`
  (invariant 10). The maps that index the blocks aren't charged. A key's shard comes from
  `softshell_core::hash::FastHasher`, which spreads the blocks of one file over every shard.
- **Recency:** each shard, and the table cache, orders its entries by their last use in a
  `BTreeMap`, so a lookup or an insert takes time logarithmic in the number of entries, under that
  shard's lock or the table cache's alone.
- **Turning them off:** a `block_cache_bytes` of 0 turns the block cache off, and a
  `max_open_files` of 0 the table cache, so every read reads each block, or opens each file, as in
  M3.6.
- **Who uses them:** reads and compactions open every SST file through the crate-private
  `iter::Tables::open`, so both share the caches. A table opened there looks for each data block
  in the block cache before it reads the file, and keeps each block it reads. A cached block was
  checked against the index when it was read, and is returned without being checked again.
  `Table::open` on its own, which tests and fuzz targets call, uses neither cache.
- **Misses at once:** no lock is held while a file opens, so two reads that miss the table cache at
  once may both open the file, and the cache keeps the second reader. A file that fails to open
  isn't cached, so the next read tries again.
- **Closing files:** evicting a reader drops the cache's handle, and the file closes once no read
  or compaction still holds the reader. So `max_open_files` bounds the cache, and reads in progress
  may hold more files open. `Tree::sweep` drops each file's reader from the table cache before it
  deletes the file, so the cache never keeps a deleted file open. A deleted file's blocks stay in
  the block cache until they are evicted; file numbers aren't reused while a database is open, so
  no other file finds them.
- **Locks:** the caches' locks come after every other lock, and nothing else is locked while one
  is held. A lock that a panic poisoned makes its shard, or the table cache, miss and keep nothing,
  so a read goes to the file instead of failing.
- **Counters:** since M4.4, the block cache counts each lookup as a hit or a miss, which
  `stats()` reports, as "Checkpoints, checks, and stats" describes.

## Checkpoints, checks, and stats

Built in M4.4. The design was:

- `checkpoint(dest)` pauses file deletions, flushes, copies every live SST through the `Vfs`,
  writes a new manifest holding a snapshot of the current version, a fresh `CURRENT`, and the same
  `IDENTITY` into `dest`, syncs them and the directory, and resumes deletions. The result opens as
  a database.
- `check()` reads and verifies every block of every live file, the manifest's level invariants,
  and every WAL record. It returns a `CheckReport` listing every problem with its file and offset,
  instead of stopping at the first one.
- `stats()` reports, per level, files, bytes, compactions, and bytes read and written; and in
  total, write and space amplification, stall count and time, block cache hits and misses, WAL
  syncs with a histogram of commits per sync, flush and compaction times, data blocks read from
  disk, and bloom filter probes and false positives. M4.2 built `stats()` with the stall counters
  only: `slowed_commits`, `compaction_stalls`, `flush_stalls`, and `stall_time`.

The code settles what the design left open:

- **A checkpoint doesn't flush.** A flush writes every commit appended so far, including commits
  after the visible sequence number that aren't durable yet, so a flushed copy wouldn't hold
  exactly the commits visible when the checkpoint began. Instead, `checkpoint` takes a snapshot at
  the visible sequence number. The snapshot pins its version, so no compaction deletes the files
  being copied, and that pin is the pause in deletions the design calls for. It copies each SST
  file the version lists, byte for byte in 1 MiB chunks, and syncs it; a memtable switch syncs
  the WAL before the memtable is queued, so a flushed file holds no commit past the snapshot. It
  writes each memtable the snapshot pins, oldest first, to a new level-0 SST file, with only the
  versions at or before the snapshot's sequence number, numbered from the source's file numbers.
  Then it writes `IDENTITY` with the same database ID, a manifest whose last sequence number is
  the snapshot's, and `CURRENT`, last. The copy has no WAL segment.
- **Checkpoint errors.** `dest` must be empty or missing, or the checkpoint returns
  `InvalidInput::DestinationNotEmpty` and writes nothing; it creates `dest` and its parents. An SST
  file that isn't the size the manifest records is `Corruption` with
  `CorruptionDetail::DiffersFromManifest`. A checkpoint that fails never halts writes, and leaves
  `dest` without `CURRENT`: opening it then fails if it holds an SST file, and otherwise creates a
  new, empty database. A copy with a memtable's file also has an empty `tmp/` directory, from the
  SST writer.
- **What the check reads.** `check` holds the manifest's lock, which every install holds while it
  appends its edit, while it copies the version set and the list of live WAL segments and reads
  `IDENTITY`, `CURRENT`, and the manifest `CURRENT` names. Then, with the lock released, it reads
  every SST file and WAL segment. It reports `IDENTITY` holding another database's ID,
  and an `IDENTITY` or `CURRENT` that doesn't read. It replays the whole manifest as a file that
  a newer one follows (`FilePosition::Earlier`), because the engine syncs each edit before going
  on, so a torn last edit is corruption too, unless a write to the manifest failed and halted
  writes; then its last edit may be torn, and the engine's version may lack it. Otherwise, a
  manifest that replays to a version, log number, or last sequence number other than the
  engine's is `DiffersFromManifest` at the manifest's end. The level invariants, 6 and 7
  below, are checked on the engine's version, and a file whose smallest key comes after its
  largest is reported too, each as `CorruptionDetail::Manifest` at offset 0 of the manifest.
- **Each SST file.** A file that is missing is `MissingFile`. One whose size, key range, or
  sequence range differs from the manifest's is `DiffersFromManifest` at offset 0. Then every
  data block is read and checked, a damaged one reported at its offset, and the rest read on.
  When every block reads, the entries, smallest and largest keys, sequence range, and raw data
  size must match the properties block, or the check reports `SstError::BadProperties` at the
  properties' offset. Every user key must pass the bloom filter, or it reports
  `SstError::FilterMissesKeys` at the filter's offset, because a lookup trusts the filter and
  would miss such a key.
- **Each WAL segment.** Each live segment is read, oldest first, with each batch right after the
  one before it, from the manifest's last sequence number on. The newest may end in a torn tail,
  because commits may be appending to it. As at open, damage of a kind a cut-short write leaves,
  in the newest segment's last 32 KiB block, reads as a torn tail, so the check doesn't report
  it. A segment a flush deleted after the lock was released is skipped; after a skipped or
  damaged segment, the next batch may start anywhere.
- **The report.** `CheckReport` lists every problem as a `StorageError`, in the order found, and
  counts the SST files, data blocks, entries, manifest edits, WAL segments, and batches it read.
  Its `Display` gives one line of counts, then each problem with its causes. The check reads
  tables without the block cache, so its reads count in no stat.
- **What the check can't reach.** Recovery replays the WAL into a level-0 file, rewrites the
  manifest, and deletes the old WAL segments before the first commit, so damage to the manifest,
  `CURRENT`, `IDENTITY`, or a WAL segment of a closed database fails the open, or is a torn tail
  the open drops, before a check can run. The check finds what an open lets through: damaged SST
  files, mainly, and damage that arises while the database is open.
- **Stats.** `StorageStats` and `LevelStats` are `#[non_exhaustive]`, with public fields.
  `user_bytes` counts each put's key and value and each delete's key. Each level's `files` and
  `bytes` are its files now; `bytes_written` counts what flushes, into level 0, and compactions
  wrote into it, `bytes_read` what compactions read from it, and `compactions` the compactions
  that wrote into it. `wal_syncs` counts successful syncs, and `commits_per_sync` has 16 buckets
  (`SYNC_BUCKETS`): bucket `i` counts syncs that covered from `2^i` to `2^(i+1) − 1` commits, and
  the last bucket every larger sync. `flush_time` and `compaction_time` sum each one's time from
  its first read or write to its install. The block cache counts each lookup as a hit or a miss,
  and `data_blocks_read` the blocks read after a miss. `filter_probes` counts each file a `get`
  searched, and `filter_false_positives` each probe the filter passed for a file that then held no
  version of the key. `write_amplification()` divides every level's `bytes_written` by
  `user_bytes`, and `space_amplification()` divides every level's bytes by the deepest non-empty
  level's. Every counter starts at 0 at open, and each is read on its own, so two may be a moment
  apart.

## Options

| Option | Default |
| :- | :- |
| `sync` | `SyncPolicy::Always`, applied by the facade; `Storage` takes a policy with each commit |
| `memtable_bytes` | 64 MiB |
| `max_immutable_memtables` | 2 |
| `max_batch_bytes` | 64 MiB |
| `block_bytes` | 4 KiB |
| `block_cache_bytes` | 64 MiB |
| `target_file_bytes` | 64 MiB |
| `l1_target_bytes` | 256 MiB |
| `l0_compaction_trigger`, `l0_slowdown`, `l0_stop` | 4, 8, 12 |
| `compaction_threads` | `clamp(cores / 2, 1, 4)` |
| `background` | `BackgroundMode::Threads` |
| `max_open_files` | 1,000 |
| `compression` | SLZ |
| `stall_timeout` | None |
| `limits` | `Limits::default()` |

## Invariants

1. A commit acknowledged under `Always` is present after any crash at any sync point.
2. After recovery, the database holds a prefix of the commit order, under every sync policy.
3. No reader sees a commit before it reaches its durability point, and visibility follows commit
   order.
4. After a failed WAL, manifest, or SST write or sync, no later write succeeds until reopen.
5. A byte changed in any WAL, manifest, SST, `CURRENT`, or `IDENTITY` file produces `Corruption`
   or a torn-tail recovery, never a wrong value and never a panic.
6. Files in levels 1–6 don't overlap within their level, and no user key's versions span two
   files of one level.
7. Every sequence number in an SST is at or below the manifest's `last_sequence`, and WAL replay
   never produces a sequence number at or below it.
8. A read at a snapshot returns the same results before and after any flush or compaction.
9. No file is deleted while a live `Version` lists it.
10. The blocks the block cache holds never add up to more than `block_cache_bytes`.
11. A point lookup of a present key, in a tree compacted into one level, reads at most one data
    block from disk; a lookup of an absent key usually reads none.

## Tests

Integration tests live in `crates/storage/tests/`, and property tests use
`softshell_core::testing::check`. Fixtures live in
`tests/fixtures/{wal,sst,manifest,current,identity}/v1/`, and fuzz targets in `fuzz/` take their
seeds from `fuzz/corpus/<target>/`.

| Invariant | Test | Task |
| :- | :- | :- |
| 1, 2 | `crash_points`: runs a workload on `FaultVfs` and crashes at every sync point, under each sync policy; `cargo xtask crash --exhaustive` drives it | M3.7 |
| 1, 2 | Process kills of a real child process, through `cargo xtask crash` | M3.8 |
| 3 | `visibility_after_sync`: a `FaultVfs` holds a sync open, and a reader on another thread must not see the commit until it returns | M3.3 |
| 3 | `group_commit_shares_syncs`: 16 threads commit while the first sync is held; exactly 2 syncs serve the 16 commits | M3.3 |
| 4 | `halt_on_sync_error` and `halt_on_flush_error`: `FaultVfs` fails one sync or write; every later write returns `Halted`, reads still work, and reopen recovers | M3.3, M3.5 |
| 4 | `halt_on_compaction_error`, `halt_on_an_inline_compaction_error`, and `a_failed_background_compaction_halts_writes`, in `crates/storage/tests/compaction.rs`: the same for a compaction's SST sync, SST rename, and manifest sync, from `compact_range`, inline work, and a compaction thread | M4.1 |
| 1, 2, 4, 5 | The rest of `crates/storage/tests/recovery.rs`: reopening with every commit after a clean close and, under both directory profiles, every synced commit after a crash; a torn tail dropped, logged, and never read again; memtable switches and a failed switch; the files open deletes and keeps; the database ID kept; foreign, missing, and damaged files, including a dropped flush edit whose WAL segment is gone and a segment recovery never created; and a first open and a reopen cut short at each write | M3.5 |
| 4 | `a_second_open_fails_with_locked`, in `write_path.rs`: a second open fails with `Locked`, and an open after close succeeds | M3.5 |
| 3, 4 | The rest of `crates/storage/tests/write_path.rs`: halting after a failed WAL write and a failed `Interval` sync, the syncer's timing, commit order across policies, dropped tickets, close, and a crash after a sync | M3.3 |
| 3 | `the_syncer_syncs_the_wal_once_a_mib_is_unsynced` and `inline_background_work_leaves_never_commits_unsynced_until_close`, in `write_path.rs`: 17 `Never` commits under 1 MiB sync nothing, the 18th makes the syncer sync them all under `BackgroundMode::Threads`, and nothing syncs before close under `Inline`; the byte counts themselves in `commit`'s unit tests | December 15, 2026 (M4.5) |
| 5 | `corruption`: flips each byte of each file type in turn, then opens, checks, and reads; since M4.4, each change the open lets through must be in the check's report, as corruption of the changed file at or before the changed byte | M3.7, extended in M4.4 |
| 5 | `crates/storage/tests/sst.rs`: every one-byte change and every cut-off copy of a table is `Corruption`; a handle outside the file or over the limit is rejected before its block is read; each layout, checksum, metaindex, properties, and index check rejects a hand-built file; and `sst_model` reads random tables as a `BTreeMap` model does | M3.4 |
| 5 | Fuzz targets `wal_segment`, `wal_batch`, `sst_block`, `sst_footer`, `sst_file`, `manifest`, `current_file`, and `identity_file` | M3.1, M3.4, M3.5 |
| 5 | `fixtures_v1`: reads every committed fixture of every version and checks its contents | M3.1, M3.4, M3.5 |
| 6, 7, 9 | `compaction_invariants`, in `src/compaction/tests.rs`: random writes, snapshots, flushes, and `compact_range` calls under small, random options, checking all three after each operation, and that the directory holds exactly the files of the current version once the snapshots are gone | M4.1 |
| 6, 7 | Under the `dev` feature, every flush and compaction checks the level invariants after it installs, and panics on a broken one. It reads only memory, because the engine's tests count every file system operation; `check()` reports a file missing from the disk | M4.4 |
| 5, 6, 7 | `crates/storage/tests/check.rs`: a sound database checks sound, new, and while commits, flushes, and compactions run; and the check reports a changed data block no read reached, a missing SST file, two SST files swapped, a changed WAL record before the newest segment's last block, a changed last manifest edit, a manifest missing an installed edit, a foreign `IDENTITY`, and a missing `CURRENT`, each with its file and offset, and every problem at once. The `check` module's unit tests check the level invariants over versions built by hand, and the SST module's unit tests the block, properties, and filter checks | M4.4 |
| 2, 3 | `crates/storage/tests/checkpoint.rs`: a checkpoint during commits under three sync policies, with switches, flushes, and compactions, opens holding exactly the commits through one sequence number between the visible ones before and after it; a commit held at its sync is left out; every level, the memtable, and its tombstones are copied, with the same database ID; a new database's copy opens empty; a destination that isn't empty is refused; and a failed checkpoint leaves no `CURRENT` and writes go on | M4.4 |
| — | `crates/storage/tests/stats.rs`: each level's files and bytes, flushes, compactions, and the bytes each read and wrote; WAL syncs by commits per sync, with group commit; block cache hits, misses, and blocks read, with the cache on and off; filter probes and false positives; and write and space amplification | M4.4 |
| 8 | `a_snapshot_reads_the_same_before_and_after_a_compaction`, in `crates/storage/tests/compaction.rs`, in both background modes; the rest of that file checks compaction filters and `compact_range` | M4.1 |
| — | `crates/storage/tests/backpressure.rs`: with a compaction held, commits slow down at `l0_slowdown`, stop at `l0_stop` writing nothing, and resume once it installs; with a flush held, a switch waits once `max_immutable_memtables` wait; a stall past `stall_timeout` returns `Stalled`, and one during which writes halt returns `Halted`; thresholds below the trigger act as the trigger; and `Inline` commits are never held back. The `backpressure` module's unit tests check the thresholds and the log lines | M4.2 |
| 8 | `model_random_ops`: random puts, deletes, snapshots, flushes, compactions, and reopens against a `BTreeMap` model | M3.7, extended in M4.1 |
| 8 | `iter_model`: forward and reverse ranges and prefixes, and point reads, at random snapshots against the model, while commits switch memtables and flush them to SST files | M3.6 |
| 3, 5, 8 | `crates/storage/tests/reads.rs`: each snapshot reads as it was, before and after a flush; the writer view sees a commit before it is visible; a memtable waiting for its flush is read; reads go on after writes halt; a damaged file is `Corruption`, and a read that fails mid-walk ends the iterator | M3.6 |
| 8 | The `iter` module's unit tests: reads over hand-built levels 1–6 against the model, a file outside the range never opened, a level that opens its next file only when the walk reaches it, and `KeyRange`'s bounds | M3.6 |
| 8 | `memtable_model`: memtable inserts and snapshots against the model | M3.2 |
| 10 | `block_cache_bound`, in `src/cache/tests.rs`: inserts 2,000 blocks of random sizes, some larger than a shard's share, into a 64 KiB cache, and checks after each insert that no shard holds more than its share and that the charges add up | M4.3 |
| — | The rest of `src/cache/tests.rs`: LRU order, replaced and removed entries, a capacity of 0, a poisoned shard, and the table cache's hits, bound, failed opens, and `forget_table`; and `crates/storage/tests/caches.rs`: reads the caches serve read nothing from the `Vfs`, options of 0 turn the caches off, and a file a compaction deletes leaves the table cache, at once or once the snapshot that pins it is gone | M4.3 |
| 11 | `op_counts`, in `crates/storage/tests/op_counts.rs`: see below | M4.3 |

M3.7 built `crash_points`, `corruption`, and `model_random_ops`. The code settles what the table
left open:

- **Sync points:** a sync point is a `sync_data`, a `sync_dir`, a `rename_durable`, or a directory
  sync inside a `rename_durable`. `crash_points` lists a workload's sync points from a run through
  a `Vfs` that records them. To crash at one, it fails that operation with `FaultVfs::fail_at`, so
  it makes nothing durable, drops the halted `Storage`, and then crashes, which leaves what a power
  loss just before that sync would. One more crash comes after the workload closes the database.
- **The workloads:** four seeded workloads run, one under each sync policy and one that draws a
  policy for each commit, each with both directory profiles, and with both `Tear::DropAll` and a
  tear at 512-byte sectors. Only explicit flushes switch memtables, and the `Interval` policy's
  period is an hour, so the WAL syncer never syncs during a workload (`write_path.rs` tests its
  timing). Since M4.1 the database opens with `BackgroundMode::Inline`, a level-0 trigger of 2,
  and a 256-byte level 1, so flushes and compactions run on the workload's thread, and the
  second flush compacts into levels 1 and 2. So every run makes the same operations in the same
  order up to its crash.
- **What a crash may leave:** the reopened database holds the state after some commit. That commit
  is at or past the last one acknowledged under `Always` or followed by a flush or a close that
  returned, and at or before the last one attempted. The database then takes a commit and keeps it
  across another reopen.
- **Changed bytes:** `corruption` changes each byte of three databases the engine wrote, with
  three masks: one closed cleanly; one whose flush failed, so an earlier WAL segment holds commits
  beside an empty newest one; and one closed right after a flush, whose last manifest edit alone
  records where its commits are. Each change must fail the open or a read with `Corruption`, and
  every value read before the failure must be right. Otherwise it must be a logged torn tail of the
  newest WAL segment or the manifest, which recovers a prefix of the commit order and reopens with
  no warning. A torn WAL segment may lose only its own commits, and a torn manifest edit none.
- **The model:** `model_random_ops` checks every snapshot taken since the last reopen, then closes
  or drops the database, opens it again, and checks that it holds every commit. Since M4.1 each
  workload also picks a background mode, small file and level sizes, and a level-0 trigger, and
  calls `compact_range` over random ranges.

The timing budgets are enforced only on the reference machine, by `cargo xtask bench` from M4.5.
CI instead runs these operation-count checks, which give the same result on every runner because
they use `BackgroundMode::Inline`, a `MemVfs` that counts calls, and fixed seeds:

- `op_counts::point_lookup_present`: after `compact_range` over 100,000 keys, each lookup reads at
  most one data block from the `Vfs`.
- `op_counts::point_lookup_absent`: over 10,000 absent keys from a fixed seed, at most 1.2% read a
  data block (the bloom filter's expected false-positive rate is about 0.8%).
- `op_counts::range_scan`: a scan of `k` keys reads at most `ceil(k × entry size / block_bytes)`
  data blocks plus one per level.
- `op_counts::write_amplification`: a fixed workload's bytes written by flushes and compactions,
  divided by the bytes callers wrote, stays within the write-amplification budget.
- `op_counts::memtable_insert_allocations`: under the `dev` feature, the memtable counts the nodes
  each insert creates (a plain counter, not an allocator hook, which would need `unsafe`), and an
  insert creates at most one node per tree level, plus one for each node it adds by splitting, as
  "The memtable" says.

M4.3 built these in a module named `op_counts`, so `cargo test op_counts` selects them, over a
`MemVfs` wrapper in `crates/storage/tests/counting/mod.rs` that counts the opens, reads, and bytes
written of SST files. The code settles what the list left open:

- **The database for reads:** 100,000 keys of 10 bytes with values of 16, compacted into one file
  of one level. The block cache is off, so every data block a read needs comes from the `Vfs`, and
  a full scan first puts every file in the table cache, so no read opens one. A lookup of a present
  key then reads exactly one block, which the test asserts. It looks up every 7th key and the last,
  which reaches every data block, because a lookup in a debug build checks a whole block.
- **Absent keys:** the odd keys between the present ones, drawn from a fixed seed, so each falls in
  the file's key range and its bloom filter decides.
- **Entry size:** 37 bytes, an entry that shares no prefix with the key before it: three one-byte
  lengths, the 18-byte internal key, and the value. No entry is larger, and a block's restart
  offsets take less than the prefixes its other entries share, so each block holds at least
  `block_bytes / 37` entries. Scans of 1 to 100,000 keys run in both directions.
- **Write amplification:** 12,500 puts of 100 random bytes to keys drawn from 12,500, under the
  default sizes scaled down 4,096 times (16 KiB memtables and files, and a 64 KiB level 1), then a
  flush, so levels 1–3 hold data. The bytes appended to SST files are divided by the keys' and
  values' bytes.
- **Memtable nodes:** under `dev`, `MemTable::node_counts` reports the nodes inserts created, the
  nodes in the tree, and its depth. With a snapshot that shares every node, an insert creates
  exactly one copy per level plus one node for each node its splits add, and without one, only the
  added nodes. The `test` check of `cargo xtask ci` runs the tests a second time with
  `--features dev`, so CI runs this test too.
