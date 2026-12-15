# Subsystem: `softshell-txn`

`softshell-txn` will provide keyspaces and transactions over `softshell-storage`. Every data model
reads and writes through it and nothing else. It guarantees that write transactions are
serializable (their combined effect equals running them one after another), that each read
transaction sees exactly one committed state, and that a commit is atomic across every keyspace it
touches: after a crash, all of it is there or none of it is. The records that shaped it are
ADR-0010 (one writer at a time, snapshot readers, serializable), ADR-0011 (a commit is visible
only after it is durable, and a failed sync halts writes), ADR-0012 (one ordered key space, with
keyspaces as key prefixes), and ADR-0019 (standard-library threads only). It contains no `unsafe`
code (ADR-0003).

## Why one writer at a time

Serializable isolation with many writers at once needs conflict detection: the engine must notice
when two transactions read and wrote overlapping data and abort one of them. That logic is a
common source of subtle bugs, and the caller must be ready to retry. With one writer at a time,
write transactions are serializable by construction, with no conflicts and no retries.

The cost is that writes don't scale with cores, and a long write transaction makes every other
writer wait. Two techniques keep throughput up for short transactions. Group commit lets one WAL
sync serve every commit waiting for it, and commit pipelining lets the next writer start while
the previous commit waits for its sync. M5.3 measures how long writers wait for the lock, and the
backlog holds optimistic concurrent writers, with that measurement as the trigger.

## Modules

| Module | Will provide | Task |
| :- | :- | :- |
| `db` | `TxnDb`: owns a `Storage`, the writer lock, and the snapshot registry; `open` and `open_in_memory` | M5.1 |
| `keyspace` | `KeyspaceId`, `Keyspace` handles, and the prefix rules | M5.1 |
| `read` | `ReadTxn`: reads at a snapshot | M5.1 |
| `write` | `WriteTxn`: buffered writes that the transaction can read back, commit, and rollback | M5.2 |
| `filter` | The registry that maps keyspace prefixes to compaction filters | M5.2 |
| `error` | `TxnError` | M5.1 |

## Opening

M5.1 builds this.

```rust
let db = TxnDb::open(vfs, Path::new("./data"), TxnOptions::default())?;
let scratch = TxnDb::open_in_memory(TxnOptions::default())?; // the same engine over a MemVfs
```

`open_in_memory` lets the data-model crates test against a real engine without depending on
`softshell-platform` themselves, as the dependency matrix in
[`docs/01-architecture.md`](../01-architecture.md#dependency-matrix) requires.

## Keyspaces

M5.1 builds this. A keyspace is a 4-byte big-endian prefix on every key, wrapped in
`KeyspaceId(u32)`.

- Keyspace 0 holds the facade's catalog and keyspace 1 is reserved for engine metadata. Only the
  facade may open a handle on either: `TxnDb::catalog_keyspace` is its one way in, and asking for
  keyspace 1 returns `ReservedKeyspace`.
- `softshell-txn` doesn't allocate keyspace IDs; the facade's catalog does. `TxnDb` keeps the set
  of dropped IDs that the facade gives it on open and after each drop, and refuses any access to
  them with `KeyspaceDropped`.
- A `Keyspace` handle adds the prefix to every key it writes and strips it from every key it
  returns, so a model never sees another keyspace's keys and can't build a key outside its own.
- A range or prefix scan is clamped to its keyspace: a scan of keyspace `k` never returns a key of
  keyspace `k + 1`. For keyspace `u32::MAX`, which has no next prefix, the scan has no upper bound
  beyond the end of the key space.

## Read transactions

M5.1 builds this.

```rust
let rx = db.begin_read();                   // snapshot = the visible sequence number now
let value: Option<Vec<u8>> = rx.get(&ks, b"key")?;
for entry in rx.range(&ks, b"a".as_slice()..b"m".as_slice(), Direction::Forward)? { /* … */ }
for entry in rx.prefix(&ks, b"user/")? { /* … */ }
```

- A `ReadTxn` sees exactly one committed state: the one at its snapshot, which includes only
  commits that reached their durability point (ADR-0011).
- Any number of read transactions run at once, on any threads. They never take the writer lock,
  and a writer never waits for them.
- Each read transaction registers its snapshot, and compaction keeps the versions it can see until
  the transaction is dropped. A long-lived read transaction therefore holds disk space;
  `TxnDb::stats` reports the age of the oldest snapshot.

## Write transactions

M5.2 builds this.

```rust
let mut tx = db.begin_write()?;             // waits until the writer lock is free
let old = tx.get(&ks, b"counter")?;         // the last appended commit plus this transaction's writes
tx.put(&ks, b"counter", b"42")?;
tx.delete(&ks, b"stale")?;
tx.commit()?;                               // or commit_with(SyncPolicy::Never); dropping tx rolls back
```

- One write transaction runs at a time. `begin_write` waits for the writer lock;
  `try_begin_write` returns at once, and `begin_write_timeout(d)` gives up after `d` with
  `LockTimeout`.
- Reads inside the transaction see the last appended commit plus the transaction's own buffered
  writes, merged in one iterator, so a range scan reflects pending puts and deletes.
- Under commit pipelining, the last appended commit may still be waiting for its sync. Reading the
  visible state instead would let this transaction overwrite changes it never saw. A crash can
  therefore erase a commit that this transaction read, and then this transaction as well, because
  the WAL keeps commits in order. Callers must not act on a value read inside a write transaction
  until its commit returns `Ok`.
- Writes are buffered in a `WriteBatch`. A write that takes the buffer past `max_txn_bytes`
  (64 MiB by default) fails with `TooLarge`, and the transaction is rolled back.
- Rollback discards the buffer. Nothing reached the WAL, so there is nothing to undo.
- The writer lock is a `Mutex<bool>` and a `Condvar`, not a `MutexGuard` held across caller code.
  Dropping a `WriteTxn`, including during a panic in the caller's closure, rolls it back and
  releases the lock without poisoning anything.

## Committing

M5.2 builds this, and M5.3 measures it.

1. Under the writer lock, `commit` hands the buffered batch to `Storage::append` with the sync
   policy, which assigns sequence numbers and appends to the WAL and the memtable.
2. It releases the writer lock, so the next write transaction can start (commit pipelining).
3. It waits on the `CommitTicket` until the commit reaches its durability point and becomes
   visible, then returns the commit's last sequence number.

- `commit` uses the database's sync policy; `commit_with(policy)` uses another one for this
  commit only. Visibility still follows commit order, so a `Never` commit queued behind an
  `Always` commit becomes visible, and returns, only after the earlier commit's sync.
  "Sync policies and the meaning of durable" in
  [`storage-engine.md`](storage-engine.md#sync-policies-and-the-meaning-of-durable) defines each
  policy.
- If the append or the sync fails, `commit` returns the storage error, and nothing of the
  transaction becomes visible. After a failed sync, every later `begin_write` returns `Halted`
  until the database is reopened.

## Isolation guarantees

| Transactions | Guarantee |
| :- | :- |
| Write | Serializable: write transactions take effect one after another, in commit order |
| Read | A consistent snapshot: one committed state, as of the moment the transaction began |
| All together | The history is serializable: each read transaction can be placed right after the last commit visible when it began |

There are no conflicts and no retries (ADR-0010).

## Compaction filters

M5.2 builds this. `TxnDb::register_filter(prefix, dropped_at)` registers a compaction filter in
the storage engine for a keyspace or for a prefix inside one, through
`Storage::add_compaction_filter`, which M4.1 built: compactions drop every version under `prefix`
older than `dropped_at`, the last sequence number of the commit that dropped it. The user chose
this shape, a prefix and a drop sequence number rather than a callback that decides each version,
on December 14, 2026. Today the only filter drops every key of a dropped keyspace. Filters live in
memory only, so the facade registers one per dropped ID on open and after each drop. A filter
drops versions only once every live snapshot is at `dropped_at` or later, so no reader sees a key
vanish ([`storage-engine.md`](storage-engine.md#compaction)).

## Errors

`TxnError` wraps `StorageError` without losing its kind, including `Corruption`, `Io`, and
`Halted`, and adds:

| Variant | Meaning |
| :- | :- |
| `TooLarge` | The transaction's buffered writes passed `max_txn_bytes`; it was rolled back |
| `KeyspaceDropped` | The keyspace was dropped |
| `ReservedKeyspace` | A caller asked for keyspace 1 |
| `LockTimeout` | `begin_write_timeout` gave up |
| `Closed` | The database was closed |

## Commit pipelining and the durable-commit budget

M5.3 builds this. The durable-commit budget in
[`docs/00-overview.md`](../00-overview.md#budgets) is measured by the `durable_commits` workload in
`bench/`: 16 threads each commit small transactions under `Always` on the reference machine,
through `cargo xtask bench durable_commits` (M4.5 builds the harness). The workload also reports:

- the time spent waiting for the writer lock as a share of commit latency, which is ADR-0010's
  trigger for concurrent writers when it passes 20%;
- the histogram of commits per WAL sync.

## Invariants

1. Write transactions are serializable, and every read transaction observes exactly the state at
   its snapshot.
2. A write transaction reads its own pending writes, in gets and in scans.
3. A commit is atomic across keyspaces: after any crash, either every key it wrote, in every
   keyspace, is present, or none is.
4. A commit never becomes visible before an earlier commit.
5. A scan of one keyspace never returns a key from another, including for keyspace `u32::MAX`.
6. Rolling back, dropping, or panicking inside a write transaction leaves no trace of it and
   releases the writer lock.
7. A read transaction completes while the writer lock is held by another thread.
8. Nobody outside the facade can read or write keyspaces 0 and 1, and nobody can reach a dropped
   keyspace.

## Tests

Integration tests live in `crates/txn/tests/`. This crate decodes nothing from disk, so it has no
fuzz target; the storage engine's targets cover the bytes underneath it.

| Invariant | Test | Task |
| :- | :- | :- |
| 1 | `history`: one writer and eight readers run a few thousand random transactions; a checker replays the commit log and checks that every reader's observations match the state at its snapshot | M5.2 |
| 2 | `read_your_writes_model`: random gets and scans inside a write transaction against a `BTreeMap` overlay | M5.2 |
| 3 | `crash_atomic_across_keyspaces`: the storage engine's crash-point run, through `TxnDb`, with transactions that span several keyspaces | M5.2 |
| 4 | `pipelining_order`: while a `FaultVfs` holds the first commit's sync, the next writer starts and commits, and its commit becomes visible only after the first | M5.3 |
| 5 | `keyspace_isolation`: neighboring keyspaces full of keys, and scans of every kind, including keyspace `u32::MAX` | M5.1 |
| 6 | `rollback_on_drop`, `panic_releases_writer_lock`, and `too_large_rolls_back` | M5.2 |
| 7 | `reader_never_takes_writer_lock`: a read transaction finishes while another thread holds a write transaction open | M5.1 |
| 8 | `reserved_and_dropped_keyspaces`: keyspace 1 returns `ReservedKeyspace`, and a dropped keyspace returns `KeyspaceDropped` for every operation | M5.1, M5.2 |
