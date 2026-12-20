# 01 — Architecture

This document describes the design. Each section names the roadmap task that builds what it
describes, and the ticks in [`roadmap.md`](roadmap.md) say which of those tasks are done.

## Principles

1. **Layered crates, one-way dependencies.** A lower layer never knows about a higher one. A crate
   depends only on the crates its row of the dependency matrix below lists, and
   `cargo xtask layers` (M0.6) checks it (ADR-0005, layered crates).
2. **One engine, three models.** There is one LSM tree, one write-ahead log (WAL), and one
   transaction manager. Each data model is a library that maps its records onto keys in keyspaces
   of its own (ADR-0012, one ordered key space).
3. **The data models are independent.** `softshell-documents` and `softshell-graph` each depend
   on `softshell-txn` and know nothing of each other. The `softshelldb` facade owns the catalog
   and joins the models. Each model is tested alone against an in-memory engine.
4. **No `unsafe`, and the OS behind one crate.** No crate contains `unsafe` code (ADR-0003). The
   engine reaches the OS only through the standard library, and only `softshell-platform` calls
   OS-specific standard-library APIs or has a `target_os` `cfg`. One exception is temporary:
   until roadmap tasks M1.3 and M1.4 build `OsVfs` on macOS and Windows, `softshell-bench` and
   `xtask/tests/crash.rs` gate their use of it on Linux (ADR-0022, Linux gates on `OsVfs` in
   the tools that need the real filesystem).
5. **Durability is a contract.** A commit is acknowledged, and becomes visible to readers, only
   after its WAL record is synced (ADR-0011, visible only when durable). Every file the engine
   writes is checksummed (ADR-0016), written once, synced, and then installed by a synced manifest
   record.
6. **Everything is bounded.** Every cache, buffer, decoder, query, traversal, and result batch has
   a configured limit. Going past one is an error, never an unbounded allocation (ADR-0017).
7. **Plain threads.** `std::thread`, `Mutex`, `Condvar`, channels, and atomics, with no async
   runtime (ADR-0019).

## Layers

| Layer | Crates (directory names) |
| :- | :- |
| 6 — tools | `cli`, `xtask`, `bench`, `fuzz` |
| 5 — facade | `softshelldb` |
| 4 — data models | `documents`, `graph` |
| 3 — transactions | `txn` |
| 2 — engine and expressions | `storage`, `expr` |
| 1 — OS behavior and formats | `platform`, `codec` |
| 0 — foundation | `core` |

## Dependency matrix

A crate may depend on the workspace crates in its row and on nothing else. The matrix counts
normal, dev, and build dependencies. No crate depends on a crate from outside the workspace
(ADR-0002, first-party dependencies only), which `cargo xtask deps` (M0.6) checks. Changing a row
is the user's decision.

| Package | Directory | May depend on |
| :- | :- | :- |
| `softshell-core` | `crates/core` | — |
| `softshell-platform` | `crates/platform` | `core` |
| `softshell-codec` | `crates/codec` | `core` |
| `softshell-storage` | `crates/storage` | `core`, `platform`, `codec` |
| `softshell-expr` | `crates/expr` | `core`, `codec` |
| `softshell-txn` | `crates/txn` | `core`, `platform`, `codec`, `storage` |
| `softshell-documents` | `crates/documents` | `core`, `codec`, `expr`, `txn` |
| `softshell-graph` | `crates/graph` | `core`, `codec`, `expr`, `txn` |
| `softshelldb` | `crates/softshelldb` | `core`, `platform`, `codec`, `storage`, `expr`, `txn`, `documents`, `graph` |
| `softshell-cli` | `crates/cli` | `core`, `codec`, `softshelldb` |
| `xtask` | `xtask` | `core`, `codec` |
| `softshell-bench` | `bench` | any workspace crate |
| `softshell-fuzz` | `fuzz` | any workspace crate |

The models test against a real engine without new edges: `softshell-txn` offers
`TxnDb::open_in_memory()`, which builds the storage engine over a `MemVfs`.

## Workspace layout

Built in M0.1 as shown, except `[workspace.dependencies]`, which M0.5 added for the first edge
between crates, and `tests/fixtures/`, which M2.1 (SDOC binary documents) added and each later
format's task adds to:

```text
.
├── Cargo.toml              # [workspace], [workspace.package], [workspace.dependencies],
│                           # [workspace.lints], profiles
├── rust-toolchain.toml     # 1.100.1, with rustfmt and clippy
├── clippy.toml             # allow-unwrap-in-tests, allow-expect-in-tests
├── .cargo/config.toml      # the `xtask` alias
├── crates/
│   ├── core/  platform/  codec/
│   ├── storage/  expr/  txn/
│   ├── documents/  graph/
│   ├── softshelldb/        # the facade
│   └── cli/                # the `softshell` binary
├── xtask/                  # guardrail checks, crash runs, benchmark and fuzz runners
├── bench/                  # benchmark workloads
├── fuzz/                   # fuzz targets; seeds in fuzz/corpus/<target>/
├── tests/fixtures/         # every version of every on-disk format
└── docs/
```

`.cargo/config.toml` makes `cargo xtask` run the `xtask` binary:

```toml
[alias]
xtask = "run --profile xtask --package xtask --"
```

The workspace lints in the root `Cargo.toml`, which every member uses through
`[lints] workspace = true`:

```toml
[workspace.lints.rust]
unsafe_code = "forbid"
missing_docs = "warn"
unreachable_pub = "warn"

[workspace.lints.clippy]
unwrap_used = "deny"
print_stdout = "deny"
print_stderr = "deny"
dbg_macro = "deny"
todo = "deny"
```

- `forbid` can't be overridden by an `allow` further down, so no file can opt out of
  ADR-0003. Each crate root also starts with `#![forbid(unsafe_code)]`, so the rule holds even if
  a manifest drops `[lints] workspace = true`; `cargo xtask unsafe` checks both.
- `softshell-cli`, `xtask`, `softshell-bench`, and `softshell-fuzz` allow `print_stdout` and
  `print_stderr` at their crate root, with a comment, because printing is their job.
- Modules that decode bytes from disk or from callers add
  `#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]`, so an out-of-bounds
  index or an overflowing length is a compile error there rather than a panic on hostile input
  (ADR-0017). These lints aren't workspace-wide, because ordinary code would drown in them.

## How the models share one tree

Every key in the LSM tree starts with a 4-byte big-endian keyspace ID, and the rest of the key
belongs to the model that owns the keyspace (ADR-0012).

| Keyspace | Owner | Holds |
| :- | :- | :- |
| `0` | The facade's catalog | The definition of every keyspace, collection, index, and graph, and the next free keyspace ID |
| `1` | The engine | Reserved for engine metadata |
| `2` and up | One model each | Allocated by the catalog, and never reused after a drop |

A model builds its keys with keycode, the order-preserving encoding in `softshell-codec`
(ADR-0013), so a range scan returns keys in value order. For example:

- a document in a collection is at `ks ++ 0x01 ++ keycode(_id)`;
- an entry of a secondary index is at `idx_ks ++ keycode(field values…) ++ keycode(_id)`;
- a graph's outgoing adjacency entry is at
  `ks ++ 0x03 ++ keycode(from) ++ keycode(label) ++ keycode(to) ++ keycode(edge_id)` (ADR-0015).

Each model's spec in `docs/subsystems/` gives its full key layout. Dropping a collection, an index,
or a graph is one catalog write: its keyspace IDs go on the dropped list, reads stop at once, and
compaction removes the keys later.

## The write path

```text
caller ─► db.write(|tx| …) ─► takes the writer lock (one write transaction at a time)
              │ reads: the last appended commit plus the transaction's own writes
              │ writes: buffered in the transaction's write batch; models add index entries
              ▼
          commit: assign sequence numbers ─► append the batch to the WAL ─► apply to the memtable
              │ release the writer lock (the next writer may start)
              ▼
          wait for durability: group commit syncs the WAL once for every waiting commit
              ▼
          publish the visible sequence number ─► readers see the commit ─► return Ok
```

- The writer lock is released before the sync, so the next transaction runs while the previous
  one waits for its sync (commit pipelining). The visible sequence number advances in commit
  order, and only past synced commits (ADR-0010, ADR-0011).
- The next write transaction therefore reads the last appended commit, which may not be synced
  yet. Read transactions never do.
- If a WAL sync fails, that commit returns an I/O error and every later write returns `Halted`
  until the database is reopened (ADR-0011).
- A background thread flushes each full memtable to a level-0 SST file, and compaction threads
  merge files between levels. Each finished file is synced, then installed by a synced manifest
  record.

The storage engine is built in M3.1–M3.6 and M4.1–M4.4, and transactions in M5.1–M5.3.

## The read path

```text
db.read(|rx| …) ─► snapshot = the visible sequence number
   get(key)    ─► active memtable ─► immutable memtables ─► level-0 files, newest first ─► L1…Ln
                   (each file: bloom filter, then index block, then data block via the block cache)
   scan(range) ─► a merging iterator over the same sources; the newest version ≤ the snapshot wins
```

Readers never take the writer lock and never block a writer. A snapshot pins the versions it can
see until it is dropped, and compaction keeps them.

## Threading

| Thread | Owns | Talks to others through |
| :- | :- | :- |
| Caller threads | Any number of read transactions, and at most one write transaction at a time | The writer lock and the commit queue |
| Group-commit leader (a waiting caller thread, not a thread of its own) | The WAL sync for every waiting commit | `Mutex` and `Condvar` |
| WAL syncer (`softshell-wal-syncer`): from open under `BackgroundMode::Threads`, and from the first `Interval` commit under `Inline` | Periodic WAL syncs for `Interval` commits, and, under `Threads`, a sync whenever 1 MiB of commits is unsynced | `Condvar` with a timeout |
| Flush (one, `softshell-flush`) | Writing immutable memtables to level-0 files | The flush lock, the version-set mutex, and a `Condvar` |
| Compaction (`softshell-compact-<n>`, `clamp(cores / 2, 1, 4)` by default) | Merging files between levels, and deleting the files no version lists | The flush lock while it installs an edit, the version-set mutex, and two `Condvar`s: one that wakes them when a compaction may be due, and one that wakes a `compact_range` caller when files it waits for are released |
| Maintenance (one, in the facade) | Removing dropped keyspaces and collecting stats | Short write transactions, like any caller |

- Lock order, outermost first: writer lock, commit queue, flush lock, version set, then one of the
  memtable publish, the commit progress, and the snapshot list, then one block cache shard or the
  table cache, which are never held together. No lock is held across a file read or write, except
  two. The commit queue is held across the WAL append, and across a memtable switch, which syncs
  the old WAL segment and creates the new one. The flush lock is held across a flush's file
  writes, a compaction's manifest edit, and a manifest rotation's file writes; no commit and no
  reader takes it. A compaction writes its new SST files with no lock held.
- A commit that backpressure holds back, under `BackgroundMode::Threads`, waits with the commit
  queue held: 1 ms for a slowdown, or until compaction or the flush thread signals a `Condvar`
  for a stall. So the commits behind it wait too, and readers never wait for it ("Backpressure"
  in [`subsystems/storage-engine.md`](subsystems/storage-engine.md)).
- Under `BackgroundMode::Inline` the storage engine starts no flush or compaction thread: the
  committing thread flushes and compacts right after its commit, with the commit queue released.
- The engine never starts a thread per call, and never makes a reader wait for I/O done for
  another reader.

## Errors

Each library crate has one error enum that implements `Display` and `std::error::Error`. Every
enum keeps these kinds apart, because a caller handles each differently:

| Kind | Meaning | What a caller does |
| :- | :- | :- |
| Corruption | Bytes on disk fail a checksum or don't decode | Stop, run `softshell check`, restore a checkpoint |
| I/O | The OS reported an error | Retry later, or check the disk |
| Limit | An input or result passed a `Limits` value | Raise the limit, or split the work |
| Invalid input | A malformed document, query, key, or option | Fix the input |
| Halted | A sync failed earlier; writes are refused (ADR-0011) | Reopen the database |
| Locked | Another process has the database open | Close the other process |

`softshelldb::Error` wraps the errors of the lower crates without losing their kind.
`softshell-cli` maps each kind to an exit code, listed in `docs/subsystems/cli-and-tools.md`.

## Public API sketch

The facade is built in M5.4, M6.6, and M7.4; this sketch shows the intended shape, and the API
will change as it is built.

```rust
use softshelldb::prelude::*;

fn main() -> Result<(), softshelldb::Error> {
    let db = Database::open("./data", Options::default())?;

    db.write(|tx| {
        tx.create_keyspace("settings")?;
        tx.create_collection("notes", CollectionOptions::default())?;
        tx.create_index("notes", IndexSpec::new("by_tag").field("tags", Order::Asc))?;
        tx.create_graph("links")?;
        Ok(())
    })?;

    db.write(|tx| {
        tx.keyspace("settings")?.put(b"theme", b"dark")?;
        let a = tx.collection("notes")?.insert(value!({ "title": "Tide tables", "tags": ["ocean"] }))?;
        let b = tx.collection("notes")?.insert(value!({ "title": "Tide pools", "tags": ["ocean"] }))?;
        let links = tx.graph("links")?;
        links.add_node(&a, "note", value!({}))?;
        links.add_node(&b, "note", value!({}))?;
        links.add_edge(&a, &b, "links_to", value!({}))?;
        Ok(())
    })?;

    let ocean_titles = db.read(|rx| {
        rx.collection("notes")?
            .find(&query!({ "tags": "ocean" }))?
            .project(&["title"])
            .sort("title", Order::Asc)
            .limit(20)
            .collect_values()
    })?;
    Ok(())
}
```

- `db.write` commits when the closure returns `Ok` and rolls back when it returns `Err`.
  `db.begin_write()` and `db.begin_read()` give explicit transaction handles.
- `value!` and `query!` build `Value`s with JSON-like syntax. `ToValue` and `FromValue` convert
  Rust types, and `record!` implements both for a plain struct, with no procedural macros and no
  serde (ADR-0013).
- `Database::open_in_memory()` runs the same engine over a `MemVfs`.

## The database directory

```text
<db>/
├── LOCK                 # held with an exclusive OS file lock while the database is open
├── IDENTITY             # the database's 128-bit ID, written once
├── CURRENT              # the name of the live manifest, replaced by a synced rename
├── MANIFEST-000005      # a log of version edits: files per level, sequence numbers, file numbers
├── 000009.wal           # write-ahead log segments, numbered
├── 000012.sst           # sorted string tables, never changed once installed
└── tmp/                 # files being written; cleared on open
```

- One process at a time may open a directory. A second open fails with the Locked error.
- On open, the engine deletes the files in `tmp/`, the WAL segments whose commits are in SST
  files, the manifests `CURRENT` doesn't name, and the SST files the manifest doesn't list, and
  logs each name. It deletes nothing else.

## Feature flags

| Feature | Crates | Enables |
| :- | :- | :- |
| `dev` | `core`, `storage`, `softshelldb` | Extra invariant checks after every flush and compaction, memtable node counters, and verbose engine events |
| `fault-injection` | `platform` | `FaultVfs` outside tests, for `cargo xtask crash` and the fuzz targets |

A crate turns a feature on only in its `[features]` table or through a dev-dependency, never
through a normal dependency, so a release build of `softshelldb` never includes either one.

## Configuration

- `Options`, a builder in `softshelldb`, holds the block cache size, the memtable size, the sync
  policy, the number of compaction threads, `Limits`, the clock, and the log sink. Each field
  documents its default.
- The settings a database was created with that affect its files, such as format versions, are
  stored in the manifest. Opening with an incompatible setting is an error, not a silent
  reinterpretation.
- Files that `softshell` reads, such as import files, are parsed with the project's own JSON
  parser under `Limits`. Unknown keys in any configuration document are an error, because a typo
  must not silently turn off a setting.
