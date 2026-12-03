# Subsystem: `softshelldb` (the facade)

`softshelldb` is the crate applications will depend on. It will own the database's lifecycle,
the catalog that names every keyspace, collection, index, and graph, the transaction API that
spans the three data models, the maintenance thread, checkpoints, checks, and stats, and it will
re-export everything a caller needs. It guarantees that one write transaction changes keys,
documents with their index entries, and graph records together or not at all, and that every
error keeps its kind on the way up. ADR-0001 (one embedded engine for key-value, document, and
graph data), ADR-0005 (layered crates; the data models never depend on each other), ADR-0010 (one
writer at a time, snapshot readers), ADR-0011 (a commit is visible only after it is durable), and
ADR-0012 (one ordered key space; the facade owns the catalog) shaped it. Nothing in it is built
yet; M5.4 starts it.

## Why a facade

`softshell-documents` and `softshell-graph` are independent libraries over `softshell-txn`, so
each can be tested alone against an in-memory engine (ADR-0005). Something must still give their
collections and graphs names, allocate their keyspaces, run them in one transaction, and do
background work such as removing the keys of a dropped collection. Putting that in one crate
keeps the catalog's format and the rules that span models in one place, and gives applications
and the `softshell` CLI one API to depend on.

The cost is a second layer over every model feature: each one appears in its model crate and
again as a facade method. The facade stays thin to keep that cost low. It holds no query,
index, or traversal logic of its own; it looks up names, opens the right keyspaces, and calls the
model crate.

## Lifecycle

M5.4 builds `open`, `open_in_memory`, `close`, and the transaction methods; M5.5 adds
`checkpoint`, `check`, and `stats`.

| Call | What it will do |
| :- | :- |
| `Database::open(dir, Options)` | Lock the directory, recover the storage engine from the manifest and the WAL, load and check the catalog, and start the background threads |
| `Database::open_in_memory(Options)` | The same over a `MemVfs` (an in-memory file system from `softshell-platform`); nothing touches the disk |
| `db.close()` | Stop the maintenance thread, wait for running flushes and compactions, sync the WAL, and release the lock. `Drop` does the same and logs any error it can't return |
| `db.checkpoint(dest)` | Write a consistent copy of the database to the empty directory `dest`, which opens as a database |
| `db.check()` | Run the storage engine's integrity checks, the catalog's checks, and each model's consistency checks, and return a report |
| `db.stats()` | Return storage stats, per-keyspace sizes, the maintenance backlog, and the age of the oldest open snapshot |

`Database` will be `Send + Sync`, so threads share one database through an `Arc<Database>`.

Opening runs these steps in order, and stops at the first error:

1. Take the exclusive lock on `<dir>/LOCK`. If another process holds it, return the Locked error.
2. Recover the storage engine (`docs/subsystems/storage-engine.md`).
3. Read catalog entries from keyspace 0. A catalog version newer than the running build is an
   error that names both versions.
4. Start the flush and compaction threads, then the maintenance thread, which resumes any index
   build left in the `building` state.

## Options

M5.4 builds this. `Options` is a builder; each method documents its default in its rustdoc.

```rust
pub struct Options { /* private fields */ }

impl Options {
    pub fn sync(self, policy: SyncPolicy) -> Self;        // default: SyncPolicy::Always
    pub fn block_cache_bytes(self, bytes: usize) -> Self;
    pub fn memtable_bytes(self, bytes: usize) -> Self;
    pub fn compaction_threads(self, n: usize) -> Self;    // default: clamp(cores / 2, 1, 4)
    pub fn limits(self, limits: Limits) -> Self;          // default: Limits::default()
    pub fn clock(self, clock: Arc<dyn Clock + Send + Sync>) -> Self;
    pub fn log_sink(self, sink: Arc<dyn LogSink + Send + Sync>) -> Self;
    pub fn maintenance(self, mode: Maintenance) -> Self;  // default: Maintenance::Background
    pub fn read_only(self, read_only: bool) -> Self;      // default: false
}

pub enum SyncPolicy {
    /// Sync the WAL before every commit returns: no acknowledged commit is lost.
    Always,
    /// Sync at most this often: a power loss can lose the last interval's commits.
    Interval(Duration),
    /// Never sync: a process crash loses nothing, a power loss can lose anything not yet synced.
    Never,
}
```

- The type is named `SyncPolicy`, not `Sync`, so `use softshelldb::prelude::*` doesn't hide the
  standard library's `Sync` trait.
- `read_only(true)` opens without the background threads and without writing anything: recovery
  replays the WAL into memory only, and every write returns an invalid-input error. `softshell
  check` and `softshell stats` open databases this way.
- `Maintenance::Manual` turns the maintenance thread off, and `db.run_maintenance()` then runs
  the pending jobs on the caller's thread, which tests and tools use.

## Transactions

M5.4 builds this over `softshell-txn` (`docs/subsystems/transactions.md`).

```rust
impl Database {
    pub fn read<T>(&self, f: impl FnOnce(&ReadTx) -> Result<T, Error>) -> Result<T, Error>;
    pub fn write<T>(&self, f: impl FnOnce(&mut WriteTx) -> Result<T, Error>) -> Result<T, Error>;
    pub fn begin_read(&self) -> Result<ReadTx, Error>;
    pub fn begin_write(&self) -> Result<WriteTx, Error>;
}
```

- `write` commits when the closure returns `Ok` and rolls back when it returns `Err`. If the
  closure panics, `write` rolls back, then lets the panic continue.
- A write transaction reads its own writes. It also reads the last appended commit, which may
  not be durable yet (ADR-0010), so code must act on what a write closure read only after `write`
  returns `Ok`. The rustdoc of `write` and `begin_write` says so.
- A read transaction sees one snapshot: the state as of the last durable commit when it began.
- Calling `write` or `begin_write` on a thread that already has a write transaction open would
  wait forever for the writer lock. Instead it returns an invalid-input error that says a write
  transaction is already open on this thread.
- A dropped `WriteTx` that was never committed rolls back.

## Key-value keyspaces

M5.4 builds this. A keyspace is a named, ordered map from byte-string keys to byte-string values.

```rust
impl WriteTx {
    pub fn create_keyspace(&mut self, name: &str) -> Result<(), Error>;
    pub fn drop_keyspace(&mut self, name: &str) -> Result<(), Error>;
    pub fn keyspace(&mut self, name: &str) -> Result<KeyspaceMut<'_>, Error>;
}

impl KeyspaceMut<'_> {
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, Error>;
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), Error>;
    pub fn delete(&mut self, key: &[u8]) -> Result<(), Error>;
    pub fn range(&self, range: impl RangeBounds<[u8]>) -> Result<KvIter<'_>, Error>;
    pub fn prefix(&self, prefix: &[u8]) -> Result<KvIter<'_>, Error>;
}
```

`ReadTx::keyspace` returns a `Keyspace` with `get`, `range`, and `prefix`. A key may be up to
`Limits::max_key_bytes` (8 KiB by default) and a value up to `Limits::max_document_bytes`
(16 MiB); the facade adds the 4-byte keyspace prefix itself. Iterators return keys in byte order.

## The catalog

M5.4 builds the catalog with keyspace entries; M6.6 adds collections and indexes, and M7.4 adds
graphs. The catalog lives in keyspace 0. Each entry's key is the keycode encoding of a tuple
(`docs/subsystems/codec.md`), and each value is an SDOC document with a `version` field for the
entry's own format and, except in `meta`, a `layout` field for the version of the key layout of
the data it describes (ADR-0016, every format versioned).

| Entry key | Value |
| :- | :- |
| `("meta")` | The catalog version, the next free keyspace ID, and the list of dropped keyspace IDs |
| `("keyspace", name)` | The keyspace ID |
| `("collection", name)` | The keyspace ID, the `_id` policy, and the collection's options |
| `("index", collection, name)` | The index's keyspace ID, its spec, and its state: `building` or `ready` |
| `("graph", name)` | The graph's keyspace ID |

- Every change to the catalog happens inside a write transaction, so it is atomic with the data
  written alongside it.
- A name is 1–128 bytes of UTF-8 with no control characters. Keyspaces, collections, and graphs
  have separate namespaces; an index name is unique within its collection.
- Keyspace IDs start at 2 and are never reused (ADR-0012). Dropping adds the IDs to the dropped
  list in the same write. Reads of a dropped name fail at once, and the maintenance thread and
  compaction remove its keys later. Dropping a collection also drops every one of its indexes.
- The facade keeps the catalog in memory behind an `Arc`, and replaces it when a transaction that
  changed it commits. A rolled-back transaction leaves the in-memory catalog unchanged.

## Collections and indexes

M6.6 builds this over `softshell-documents` (`docs/subsystems/documents.md`), which defines
`CollectionOptions`, `IndexSpec`, and the collection methods.

```rust
impl WriteTx {
    pub fn create_collection(&mut self, name: &str, options: CollectionOptions) -> Result<(), Error>;
    pub fn drop_collection(&mut self, name: &str) -> Result<(), Error>;
    pub fn create_index(&mut self, collection: &str, spec: IndexSpec) -> Result<(), Error>;
    pub fn drop_index(&mut self, collection: &str, name: &str) -> Result<(), Error>;
    pub fn collection(&mut self, name: &str) -> Result<CollectionMut<'_>, Error>;
}
```

- `create_index` on an empty collection makes the index `ready` at once. On a non-empty one it
  creates the index in the `building` state, and the maintenance thread fills it in batches of
  short write transactions, resuming where it stopped after a crash or a reopen.
- The planner uses an index only once it is `ready`. While an index builds, writes to the
  collection still maintain it, so the build only has to cover documents written before it
  started.

## Graphs, and one transaction across three models

M7.4 builds this over `softshell-graph` (`docs/subsystems/graph.md`).

```rust
impl WriteTx {
    pub fn create_graph(&mut self, name: &str) -> Result<(), Error>;
    pub fn drop_graph(&mut self, name: &str) -> Result<(), Error>;
    pub fn graph(&mut self, name: &str) -> Result<GraphMut<'_>, Error>;
}
```

- One `WriteTx` can hold a `KeyspaceMut`, a `CollectionMut`, and a `GraphMut` in turn, and every
  change through them commits or rolls back together, because all three write to the same
  transaction over one key space (ADR-0012).
- The facade doesn't link documents to graph nodes. An application may use a document's `_id`
  as a node ID, but deleting the document doesn't delete the node; the application deletes both
  in one transaction.

## The maintenance thread

M5.5 builds the thread and the dropped-keyspace sweep; M6.6 adds index builds. One thread runs
jobs in short write transactions, each bounded by a time budget (50 ms by default), and releases
the writer lock between batches so callers' writes aren't starved:

| Job | When it runs |
| :- | :- |
| Dropped-keyspace sweep | A dropped keyspace still has keys: check that `softshell-txn` registered its compaction filter, which drops the keys as compaction meets them, and record the bytes still waiting |
| Index build | An index is in the `building` state |
| Stats refresh | Every 10 seconds: refresh the per-keyspace size estimates that `db.stats()` reports |

A job that fails logs the error and retries on the next round. If the database halts after a
failed sync (ADR-0011), the thread stops, and `db.stats()` reports why.

## Checkpoints, checks, and stats

M5.5 builds these on the storage engine's checkpoints, integrity checks, and stats from M4.4.

- `db.checkpoint(dest)` writes a copy as of one committed state. Immutable SST files are
  hard-linked when `dest` is on the same file system and copied otherwise; the WAL is copied up
  to the visible sequence number; the copy gets a manifest of its own and is synced before the
  call returns.
- `db.check()` returns a `CheckReport` listing each problem with the file or keyspace it is in.
  It covers the storage engine's checks, the catalog (every live entry's keyspace ID is below the
  next free ID and not on the dropped list), each ready index against its collection (M6.6), and
  each edge's record against its two adjacency keys (M7.4).
- `db.stats()` returns a `Stats` value: the storage engine's level sizes, file counts, cache hit
  rates, and amplification, the transaction layer's writer-lock wait times, per-keyspace size
  estimates, the maintenance backlog, and the oldest snapshot's age.

## Tools for the CLI

M4.6 builds a `softshelldb::admin` module with three functions that wrap the storage engine's
checks, file decoders, and stats, because the dependency matrix lets `softshell-cli` depend on
`softshelldb` but not on `softshell-storage` (`docs/01-architecture.md`). M5.5 and later tasks
route them through `Database` once it exists.

```rust
pub mod admin {
    pub fn check_dir(dir: &Path) -> Result<CheckReport, Error>;
    pub fn dump_file(path: &Path, kind: FileKind, out: &mut dyn Write) -> Result<(), Error>;
    pub fn stats_dir(dir: &Path) -> Result<Stats, Error>;
}
```

## Errors

M5.4 builds this. `softshelldb::Error` wraps the error of each lower crate and adds the facade's
own cases: `NotFound { kind, name }`, `AlreadyExists { kind, name }`, and `InvalidName`.

```rust
impl Error {
    pub fn kind(&self) -> ErrorKind;
}

pub enum ErrorKind { Corruption, Io, Limit, InvalidInput, Halted, Locked }
```

- `kind()` returns the kind of the wrapped error unchanged, so a corruption found in an SST block
  is `ErrorKind::Corruption` at the top. `NotFound`, `AlreadyExists`, and `InvalidName` are
  `InvalidInput`.
- `Display` names the operation and the object, such as the collection or the file. `source()`
  returns the wrapped error.
- `softshell-cli` maps each `ErrorKind` to an exit code (`docs/subsystems/cli-and-tools.md`).

## The prelude, macros, and examples

M5.4 builds the prelude, M6.6 and M7.4 extend it, and M8.4 writes the examples.

- `softshelldb::prelude` brings in `Database`, `Options`, `SyncPolicy`, `Error`, `ErrorKind`,
  `Value`, `Id`, `Timestamp`, `Limits`, `ToValue`, `FromValue`, the macros `value!`, `query!`,
  and `record!`, `CollectionOptions`, `IndexSpec`, `Order`, and `Direction`.
- `crates/softshelldb/examples/` holds `key_value.rs`, `documents.rs`, `graph.rs`, and
  `all_models.rs`. `cargo test` builds each one, and the crate's rustdoc runs the same code as
  doc tests.

## Invariants

1. A name maps to at most one live keyspace ID, and a keyspace ID is never allocated twice.
2. A catalog change and the data written in the same transaction commit or roll back together.
3. A write closure that returns `Err` or panics leaves no change behind, in the data or in the
   in-memory catalog.
4. After a crash at any sync point, every transaction that touched several models is either fully
   present or fully absent, and every transaction acknowledged under `SyncPolicy::Always` is
   present.
5. `Error::kind()` returns the kind of the error that caused it.
6. A dropped keyspace's keys are unreadable as soon as the drop commits, and gone from the files
   after the sweep and compaction finish.
7. The planner never uses an index in the `building` state, and a `ready` index returns the same
   documents as a full scan.
8. A checkpoint opens as a database, and its contents equal the source's at one committed
   sequence number.
9. A second open of the same directory, from this process or another, fails with the Locked
   error while the first is open.

## Tests

| Invariant | Test (in `crates/softshelldb/tests/`) | Task |
| :- | :- | :- |
| 1 | `catalog_model`: random creates and drops against a `BTreeMap` model, with reopens; checks every name's ID and that no ID repeats | M5.4, extended by M6.6 and M7.4 |
| 2, 3 | `rolled_back_catalog_change_leaves_no_trace` and `panicking_write_closure_rolls_back` | M5.4 |
| 4 | `crash.rs`: transactions that put a key, insert a document with an index entry, and add an edge, crashed by `FaultVfs` at every sync point | M7.4 |
| 5 | `error_kind_survives_wrapping`: a corrupted SST block and a failed sync, each checked for its exact `ErrorKind` | M5.4 |
| 6 | `dropped_keyspace_is_unreadable_then_swept` | M5.5 |
| 7 | `index_build_resumes_after_crash` and `ready_index_matches_full_scan` | M6.6 |
| 8 | `checkpoint_opens_as_database` | M5.5 |
| 9 | `second_open_returns_locked` | M5.4 |

M5.4 also adds `nested_write_on_same_thread_is_an_error` and a compile-time check that `Database`
is `Send + Sync`. M8.4's examples double as doc tests.
