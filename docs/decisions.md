# Decision log

Each significant or hard-to-reverse decision in softshellDB has one architecture decision record
(ADR) here. Records are numbered in the order they were made and never renumbered. A record that
no longer holds is superseded by a new one, and only its `Status` line changes.

This log starts again at ADR-0001 after the reset of December 2, 2026 (commit `31ba207`), which
removed the earlier code and documents. Records from before the reset live only in Git history,
under the same numbers, and none of them applies unless a record here repeats it.

## ADR-0001 — Scope: one embedded engine for key-value, document, and graph data

- **Status:** Accepted (the user's choice, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** The design before the reset covered six data models (key-value, documents, graph,
  time-series, full-text search, and vector search), a network server, and a client, over twelve
  milestones. On 2026-12-02 the user asked for a NoSQL engine that uses the document, key-value,
  and graph models, as secure as possible without substantially sacrificing performance. Every
  extra model and every network listener adds code to test, fuzz, and keep crash-safe. A server
  that accepts connections from other hosts also needs Transport Layer Security (TLS), which needs
  cryptography that this project could get only from a third party or by writing it, and both are
  ruled out (ADR-0002).
- **Decision** (the user chose "library and CLI" from three options on 2026-12-02):
  softshellDB is an embedded database engine: a Rust library, `softshelldb`, that an application
  links and calls, plus a command-line tool, `softshell`, for inspecting and maintaining a
  database. It stores three data models over one storage engine, and one transaction can touch all
  three:
  - key-value: ordered keyspaces with get, put, delete, and range and prefix scans;
  - documents: collections of JSON-like documents with secondary indexes and query documents;
  - graph: property graphs with labeled, directed edges, neighbor queries, traversals, and
    shortest paths.
- **Consequences:**
  - Good: the attack surface is the files on disk and the values an application passes in, with
    no network listener. The roadmap ends in nine milestones (M0–M8) instead of thirteen.
  - Bad: a program in another process or on another host can't reach a database. Time-series,
    full-text search, and vector search need workarounds in application code, such as a document
    index on a timestamp field.
  - Follow-up: the backlog in `docs/roadmap.md` holds the server, the client, and the three
    dropped models, each with its trigger.
- **Alternatives considered:**
  - A library, a CLI, and a server bound to the loopback address only, with API tokens: one more
    milestone and a network parser to fuzz, for a server that still can't leave the machine.
  - A library only: inspection and repair would need a program of the user's own.
  - Keeping all six models: about twice the code to make crash-safe before a first release.
- **Revisit when:** an issue shows a workload that needs a model or a network server this scope
  leaves out, with numbers showing the workaround misses a budget in `docs/00-overview.md`.

## ADR-0002 — First-party dependencies only; port the pre-reset foundation

- **Status:** Accepted (the user's choice, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** The user requires first-party dependencies only, from the crates.io user
  `jabbott-iii` and the GitHub account `jabbott-iii`. A survey on 2026-12-02 found:
  - crates.io: the Nadir game engine's crates at 0.4.0 and three `rustedscreep` crates. Every one
    lists `jabbott-iii` as its only owner. `rustedscreep` builds on `screeps-game-api`, which is
    third party.
  - GitHub: `hardshellDB` and `Aegis` hold documents only, with no code.
  - This repository's own history: commit `0460966`, from before the reset, has the `core`,
    `codec`, and `xtask` crates. On 2026-12-02 their 279 tests passed, and `cargo xtask ci`
    reported `== ci: all 9 checks passed`, on toolchain 1.99.1.
- **Decision** (the user chose "port the pre-reset code" from three options on 2026-12-02):
  - The only allowed publisher is `jabbott-iii`, as `.claude/rules/dependencies.md` records.
  - The workspace starts with no dependencies outside itself. Roadmap tasks M0.2–M0.6 port the
    pre-reset `core`, `codec`, and `xtask` code from commit `0460966`, reviewed against the
    current rules, instead of depending on the Nadir crates.
  - A third-party crate needs one of the four reasons in `.claude/rules/dependencies.md` and the
    user's approval.
- **Consequences:**
  - Good: every line that runs is in this repository or the Rust standard library. No supply-chain
    update can change the engine's behavior, and every on-disk format is defined here.
  - Bad: the project writes and maintains its own checksums, compression, JSON parser, CLI
    parser, test harness, and fuzzer.
  - Follow-up: `docs/02-dependency-policy.md` records each build-or-buy decision; `cargo xtask
    deps` (M0.6) fails the build on any crate from outside the workspace.
- **Alternatives considered:**
  - Depend on `nadir-core` 0.4.0: it has logging, a CLI parser, PCG32, an IEEE CRC-32, and a
    property-test harness, with no dependencies and no `unsafe`. It lacks CRC-32C, varints, byte
    readers, and size limits, and its API changes with a game engine's needs.
  - Depend on `nadir-codec` 0.4.0: it has a JSON and JSONC parser with limits and KLZ compression,
    but it also brings PNG, audio, and level decoders the engine would never call. A database's
    stored compression format must not change because a game engine changed it.
  - Write everything again from nothing: the same result as porting, with more work.
- **Revisit when:** a crate from `jabbott-iii` offers a component the engine needs, with no
  third-party crate in its tree, or a need meets one of the four reasons for an exception.

## ADR-0003 — No `unsafe` code; OS access through the standard library only

- **Status:** Accepted (the user's choice, 2026-12-02). ADR-0022 adds a temporary exception to
  its platform `cfg` rule, for the tools that need `OsVfs` before it is built on macOS and Windows.
- **Date:** 2026-12-02
- **Context:** The user asked to limit `unsafe` as much as possible. `unsafe` code is where Rust's
  memory-safety guarantees stop, and a bug there can corrupt memory instead of failing with an
  error. Before the reset, `unsafe` was allowed in two OS crates, for file syncing, locking, and
  randomness. A probe on 2026-12-02 (Rust 1.99, Linux, under `#![forbid(unsafe_code)]`) showed the
  standard library already covers the file operations the engine needs: `File::try_lock` (stable
  since Rust 1.89), positional reads and writes (`read_exact_at`, `write_at`), `sync_data`, and
  `sync_all` on a directory. The pre-reset CRC-32C, written in safe Rust with eight-byte tables
  ("slicing-by-8"), ran at 1.56–1.59 GB/s on one thread of the reference machine.
- **Decision** (the user chose "zero unsafe" over "one audited crate" on 2026-12-02):
  - No crate in the workspace contains `unsafe` code. `[workspace.lints]` sets
    `unsafe_code = "forbid"`, every crate root has `#![forbid(unsafe_code)]`, and
    `cargo xtask unsafe` (M0.6) checks both.
  - The engine reaches the OS only through the standard library. All platform `cfg` lives in
    `softshell-platform`.
  - An exception needs a new ADR with a benchmark on the reference machine that shows the gain.
- **Consequences:**
  - Good: memory-safety bugs can come only from the standard library or the compiler, not from
    this code. No `// SAFETY:` comments to audit, and no need for Miri in CI.
  - Bad: no memory-mapped files (`mmap`), no `io_uring`, no SIMD intrinsics, and no OS call the
    standard library doesn't wrap. CRC-32C runs in software, about 1.6 GB/s here against several
    times that for the CPU's CRC instruction; at the random-write budget that is under 2% of one
    core. OS randomness has no stable safe API on Windows (ADR-0006 lists the targets).
  - Follow-up: M4.5 measures the checksum share of write-path CPU time; the backlog holds a
    hardware-CRC exception with that trigger. M1.2–M1.4 verify what each OS's standard-library
    calls do.
- **Alternatives considered:**
  - `unsafe` in one small `softshell-sys` crate, each block documented and run under Miri: allows
    hardware CRC-32C and OS calls the standard library lacks, at the cost of a memory-safety
    surface to audit.
  - `unsafe` wherever a benchmark asks for it: the usual choice for databases, and the source of
    many of their memory-safety bugs.
- **Revisit when:** a benchmark in `bench/` on the reference machine shows a budget in
  `docs/00-overview.md` can't be met without `unsafe`.

## ADR-0004 — An Apache-2.0 header on every source file; `NOTICE` at the root

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** softshellDB is licensed under the Apache License, Version 2.0 (`LICENSE`), with a
  `NOTICE` file at the root. Files copied out of the repository lose that context unless each one
  says its license. The pre-reset code put the header on every source file, and
  `CONTRIBUTING.md` asks contributors to do the same.
- **Decision:** every `.rs` file starts with the short Apache-2.0 header that `cargo xtask headers`
  (M0.6) checks. The root keeps `LICENSE` and `NOTICE`, and each published crate carries copies of
  both.
- **Consequences:**
  - Good: the license travels with each file. A missing header fails CI.
  - Bad: a few lines at the top of every file.
- **Alternatives considered:** a license only at the root, which loses the license on copied
  files; SPDX identifiers alone, which some readers don't recognize.
- **Revisit when:** the project changes its license.

## ADR-0005 — Layered crates with a one-way dependency matrix

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** A database mixes code with different kinds of risk: OS calls, decoders of files on
  disk, the storage engine, and the data models. When any crate can call any other, a change in
  one place can break an invariant somewhere unexpected, and a model can grow a hidden dependency
  on another model.
- **Decision:** the workspace is a set of crates in layers. A crate depends only on crates in
  lower layers, and only on the ones its row of the dependency matrix in
  `docs/01-architecture.md` lists. The data-model crates, `softshell-documents` and
  `softshell-graph`, never depend on each other; the `softshelldb` facade joins them.
  `cargo xtask layers` (M0.6) checks the matrix.
- **Consequences:**
  - Good: each model is tested alone against an in-memory engine. A crate's possible effects are
    visible from its manifest.
  - Bad: features that span models, such as one transaction over all three, live in the facade
    and need glue code there.
  - Follow-up: changing the matrix is a decision the user makes
    (`.claude/rules/pair-programming.md`).
- **Alternatives considered:** one large crate, which compiles slower and hides layering
  mistakes; a crate per module, which multiplies manifests for little gain.
- **Revisit when:** a feature needs an edge the matrix forbids and the facade can't host it.

## ADR-0006 — Targets: 64-bit Linux, macOS, and Windows, on local filesystems

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** Durability depends on what the OS and filesystem promise when a program asks them
  to sync. Those promises differ by OS, and network filesystems such as NFS and SMB weaken them
  further: locks and syncs may not reach the server in order.
- **Decision:**
  - Linux on x86_64 and aarch64, macOS 13 or later on aarch64 (Apple Silicon), and Windows 10 or
    later on x86_64.
  - Work moves through Linux, then macOS, then Windows, within every milestone.
  - The database directory must be on a local filesystem. 32-bit targets, WebAssembly, `no_std`,
    mobile OSes, and network filesystems aren't supported.
- **Consequences:**
  - Good: three OS behaviors to specify and test, each in CI (M0.8).
  - Bad: users on Intel Macs, 32-bit systems, or network storage aren't served.
  - Follow-up: `docs/03-platforms.md` specifies each OS's durability calls; M1.2–M1.4 verify them.
- **Alternatives considered:** Linux only, which leaves most desktop developers out; supporting
  network filesystems, which can't keep the durability promise.
- **Revisit when:** an issue asks for another target and a CI runner for it exists.

## ADR-0007 — Storage engine: a log-structured merge tree with leveled compaction

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** All three models reduce to an ordered key-value store: documents and their index
  entries, graph nodes and adjacency entries, and plain keys. The two common designs are a B+tree,
  which updates pages in place, and a log-structured merge tree (LSM tree), which appends writes
  to a log and an in-memory table, then writes sorted, immutable files in the background and
  merges them over time (compaction).
- **Decision:** the storage engine is an LSM tree: a write-ahead log (WAL), a memtable, sorted
  string table (SST) files with bloom filters (small bit arrays that answer "definitely not in
  this file" without reading it), and leveled compaction, where each level is about 10 times the
  size of the one above and holds files whose key ranges don't overlap.
- **Consequences:**
  - Good: writes are sequential appends, so write throughput is high. Files never change after
    they are written, which makes crash recovery and checksumming simple: a file is either fully
    installed by the manifest or ignored. Compression works per block.
  - Bad: a point read may check several levels (bloom filters keep this to about one disk read).
    Compaction rewrites data, so each byte is written several times (write amplification), and
    deleted data takes space until compaction removes it.
  - Follow-up: M4.5 measures write and space amplification against their budgets.
- **Alternatives considered:**
  - A B+tree with a WAL: faster reads, but in-place page updates need torn-page protection and
    usually a page cache built on `mmap`, which ADR-0003 rules out.
  - Tiered compaction: lower write amplification, higher space amplification and read cost.
- **Revisit when:** M4.5 shows read budgets missed because of level count, or write
  amplification above its budget.

## ADR-0008 — Positional reads through the engine's own block cache; no `mmap`

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** Memory-mapping files needs `unsafe` (ADR-0003). It also turns an I/O error into a
  signal that kills the process, and leaves which pages stay in memory to the OS.
- **Decision:** the engine reads SST blocks with positional reads (`read_exact_at` on Unix,
  `seek_read` on Windows) into a block cache it owns, with a configured size. It doesn't use
  direct I/O; the OS page cache stays in use under the block cache.
- **Consequences:**
  - Good: I/O errors are ordinary `Result`s. Memory use is bounded by configuration. Checksums
    are verified once, when a block enters the cache.
  - Bad: a block may sit in both the OS page cache and the block cache, which costs memory. Each
    cache miss copies a block.
- **Alternatives considered:** `mmap` (ruled out by ADR-0003); direct I/O, which bypasses the OS
  cache but needs aligned buffers and per-OS flags, and is in the backlog.
- **Revisit when:** M4.5 shows the double caching keeps a read budget from being met.

## ADR-0009 — Memtable: a persistent copy-on-write B-tree in safe Rust

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** The memtable holds recent writes in key order. Readers need a stable view of it
  while the writer keeps adding to it. The usual structure, a lock-free skip list, needs `unsafe`.
- **Decision:** the memtable is a persistent B-tree: an update copies the nodes on the path from
  the root to the changed leaf and shares every other node through `Arc`. Each commit publishes a
  new root, and a reader holds the root it started with.
- **Consequences:**
  - Good: snapshots cost one `Arc` clone. Readers never block the writer, and no `unsafe` is
    needed.
  - Bad: each write allocates a path of nodes, about the tree's depth (three or four nodes). M4.5
    measures whether this keeps the random-write budget.
- **Alternatives considered:** a skip list (needs `unsafe`); a `BTreeMap` behind a read-write
  lock, which makes readers wait for the writer.
- **Revisit when:** M4.5 shows memtable inserts above 30% of write-path CPU time.

## ADR-0010 — Transactions: one writer at a time, snapshot readers, serializable

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** Serializable isolation means the result of running transactions at the same time
  equals some order of running them one after another. Getting this right with many concurrent
  writers needs conflict detection, which is a common source of subtle bugs. Embedded workloads
  usually have short write transactions.
- **Decision:** at most one write transaction runs at a time, holding the writer lock. Any number
  of read transactions run at the same time, each on a snapshot: the state as of the last commit
  that was durable when it started. Readers never block the writer, and the writer never blocks
  readers. Group commit (one sync for every commit waiting on it) and commit pipelining (the next
  writer starts while the previous commit waits for its sync) keep throughput up.
- **Consequences:**
  - Good: serializable by construction, with no conflicts to detect and no retries.
  - Bad: a long write transaction stalls every other writer. Write throughput doesn't scale with
    cores.
  - Follow-up: M5.3 measures writer-lock waiting; the backlog holds optimistic concurrent writers
    with that trigger.
- **Alternatives considered:** optimistic concurrency with serializable snapshot isolation (more
  throughput, much more complexity); two-phase locking (deadlocks).
- **Revisit when:** M5.3 shows time waiting for the writer lock above 20% of commit latency at 16
  committing threads.

## ADR-0011 — A commit is visible only after it is durable; a failed sync halts writes

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** If readers could see a commit before its WAL record is synced, a crash could make
  data that someone already read disappear. Separately, when a sync fails, Linux may mark the
  failed pages clean and drop the error, so retrying the sync can report success for data that
  never reached the disk (PostgreSQL's 2018 "fsyncgate" bug).
- **Decision:**
  - A commit becomes visible to new readers, and `commit` returns success, only after its WAL
    record is synced under the database's sync policy.
  - A failed WAL or manifest sync is never retried. The commit that hit it returns an I/O error,
    and every later write returns `Halted` until the database is reopened, which recovers from the
    WAL. Reads keep working.
- **Consequences:**
  - Good: no reader ever sees data a crash can take back. A sync failure can't turn into silent
    data loss.
  - Bad: a transient sync error stops writes until the application reopens the database.
- **Alternatives considered:** visible on append, before the sync (readers can see data that is
  then lost); retrying failed syncs (unsafe on Linux).
- **Revisit when:** an OS documents sync errors that are safe to retry and the project supports
  only such OSes.

## ADR-0012 — One ordered key space; keyspaces are prefixes; the facade owns the catalog

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** One transaction must be able to change a document, its index entries, a graph
  edge, and a plain key atomically. Separate trees per model would need a transaction protocol
  across trees.
- **Decision:**
  - The engine has one LSM tree, one WAL, and one sequence of commits.
  - Every key starts with a 4-byte big-endian keyspace ID. Keyspace 0 is the catalog, keyspace 1
    is reserved for engine metadata, and the catalog allocates IDs from 2 up, one per
    key-value keyspace, collection, index, and graph. An ID is never reused after a drop.
  - Each model is a library that lays out its own keys inside the keyspaces it owns. The
    `softshelldb` facade owns the catalog: the names, IDs, and definitions of everything.
- **Consequences:**
  - Good: atomic commits across models come free. Dropping a collection is one catalog write;
    compaction removes its keys later.
  - Bad: every key pays 4 bytes of prefix (shared prefixes compress well in SST blocks).
- **Alternatives considered:** a tree per collection or graph (cross-tree atomicity needed);
  column families with separate memtables (more complexity than the three models need).
- **Revisit when:** M4.5 shows the prefix costing over 5% of a budget.

## ADR-0013 — The value model, SDOC documents, and order-preserving keycode

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** Documents and graph properties need a JSON-like value type that can also hold
  binary data, timestamps, and IDs. Stored documents need a compact binary encoding, and index
  keys need an encoding whose byte order matches value order, so a range scan returns values in
  order. JSON itself has no single representation for every float, and NaN (not a number) breaks
  ordering.
- **Decision:**
  - `Value` has ten variants: null, bool, 64-bit integer, 64-bit float, UTF-8 string, bytes,
    timestamp (nanoseconds since 1970 in UTC), 128-bit ID, array, and object (keys in insertion
    order, no repeats). The pre-reset `F32Vec` variant, for vector search, isn't ported.
  - SDOC is the binary encoding of a `Value` on disk, with a version byte.
  - Keycode encodes a `Value` so that comparing the bytes compares the values, across types too.
  - There is one canonical NaN: every NaN becomes the same bit pattern when stored, and sorts
    after every other float.
  - Rust types convert to and from `Value` through `ToValue` and `FromValue`, with a `record!`
    macro for plain structs, and no serde (a third-party crate).
- **Consequences:**
  - Good: one value model for documents, graph properties, and query documents. Index scans are
    byte comparisons.
  - Bad: three encodings to specify, version, and fuzz. JSON loses the distinction between bytes,
    timestamps, and IDs unless it uses the extended-JSON forms the codec spec defines.
- **Alternatives considered:** storing JSON text (slow to parse, larger); a schema per collection
  (less flexible than JSON-like documents).
- **Revisit when:** an issue needs a value type that the ten variants can't represent.

## ADR-0014 — Queries are documents parsed into a typed tree; a rule-based planner

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** Applications need to find documents by field values and to filter graph
  traversals. A query language with its own text syntax needs a lexer, a grammar, and error
  messages, and a cost-based planner needs statistics.
- **Decision:**
  - A query is a document, such as `{ "tags": "ocean", "year": { "$gte": 2020 } }`, parsed into
    a typed syntax tree in `softshell-expr`. Supported operators: comparisons, `$in`, `$nin`,
    `$exists`, `$type`, `$prefix`, `$and`, `$or`, and `$not`. There are no regular expressions,
    because a crafted pattern can take exponential time, and no scripting.
  - Updates use `$set`, `$unset`, `$inc`, `$push`, and `$pull`.
  - A rule-based planner picks a secondary index when the query has an equality or range on its
    leading fields, and a full scan otherwise. `explain` shows the choice.
- **Consequences:**
  - Good: one parser to fuzz. Every query runs under `Limits` (ADR-0017).
  - Bad: no joins, and the planner can pick a worse index than a cost-based one would.
- **Alternatives considered:** a SQL-like text language (more to parse and secure); a cost-based
  planner (needs statistics and more code).
- **Revisit when:** an issue shows the rule-based planner choosing an index that misses the
  indexed-query budget.

## ADR-0015 — Graph: one key per edge direction; neighbor queries are prefix scans

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** Graph queries mostly ask for a node's neighbors, often filtered by edge label and
  direction. Storing each node's adjacency list as one value makes a high-degree node a large
  value that every edge change rewrites.
- **Decision:** a graph stores each node and each edge as one record, and each edge also as two
  adjacency keys, one under its source (outgoing) and one under its target (incoming). An
  adjacency key is the node ID, the edge label, the neighbor ID, and the edge ID, each in
  keycode, so the neighbors of a node with a given label and direction are one prefix scan. Adding
  or removing an edge writes three keys in one transaction.
- **Consequences:**
  - Good: an edge change costs the same at any node degree. A neighbor query reads only matching
    keys, in order.
  - Bad: each edge costs three keys. Removing a node must also remove every edge that touches it.
- **Alternatives considered:** an adjacency list per node (rewrites grow with degree); outgoing
  keys only (incoming queries would need a full scan).
- **Revisit when:** M7.2 shows the 2-hop budget missed because of key count.

## ADR-0016 — CRC-32C on every record and block; every format versioned, with fixtures kept

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** Disks, controllers, and filesystems can return bytes that differ from what was
  written, and a crash can leave a partial write. Without checksums the engine would serve
  corrupted data as if it were correct. File formats also change over time, and data written by
  one version must stay readable or be clearly rejected by the next.
- **Decision:**
  - Every WAL record, manifest record, and SST block carries a masked CRC-32C (the Castagnoli
    cyclic redundancy check, masked so that a CRC over bytes containing a CRC stays strong). A
    mismatch is reported as corruption and never repaired silently. CRC-32C detects accidental
    damage, not deliberate tampering (ADR-0020).
  - Every file type starts with a magic number and a format version. A change to an on-disk
    format bumps its version, keeps the old version readable or rejects it with a clear error,
    and adds fixtures under `tests/fixtures/<format>/v<N>/` that tests read forever.
- **Consequences:**
  - Good: corruption shows up as an error, never as a wrong answer. Old databases keep opening.
  - Bad: checksum CPU cost on every read and write (measured in M4.5), and fixtures to keep.
- **Alternatives considered:** checksums only on WAL records (silent SST corruption); a
  cryptographic hash (slower, and only useful with a key, which ADR-0020 leaves out).
- **Revisit when:** M4.5 shows checksumming above 10% of write-path CPU time.

## ADR-0017 — Limits on every input; hostile input returns an error, never a panic

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** A database reads files that may be corrupted or crafted, and values, documents,
  queries, and import files that an application may have taken from its own users. A panic, a
  hang, a stack overflow, or an allocation sized by a length field in the input is a
  denial-of-service bug at best.
- **Decision:**
  - Every decoder and every query runs under `softshell_core::limits::Limits`: maximum nesting
    depth, document size, string size, entry count, key size, decompressed size, traversal depth,
    visited nodes, and result count. A declared size is checked against its limit, and against
    the input that remains, before anything is allocated.
  - Exceeding a limit returns a limit error. Malformed input returns a corruption or invalid-input
    error. No input causes a panic, a hang, or undefined behavior.
  - Decoders deny `clippy::indexing_slicing` and `clippy::arithmetic_side_effects`, so an
    out-of-bounds index or an overflowing length is a compile error there.
  - Every decoder has a fuzz target in `fuzz/` (ADR-0018).
- **Consequences:**
  - Good: memory and time per operation are bounded by configuration.
  - Bad: a legitimate input larger than a default limit fails until the caller raises the limit.
- **Alternatives considered:** limits only at the API surface (decoders deeper in the engine
  would still trust lengths in files).
- **Revisit when:** an issue reports a default limit rejecting a reasonable workload.

## ADR-0018 — Testing: a fault-injecting filesystem, process kills, and our own fuzzer

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** Crash-consistency bugs show up only when a crash lands at the wrong moment, which
  ordinary tests never hit. Fuzzers such as `cargo fuzz` and libFuzzer are third party
  (ADR-0002).
- **Decision:**
  - All file access goes through the `Vfs` trait in `softshell-platform`. `FaultVfs` wraps another
    `Vfs` and can simulate a crash at any sync point: it drops writes that weren't synced, tears
    the last write, and injects I/O errors at chosen calls.
  - `cargo xtask crash --exhaustive` runs a workload and simulates a crash at every sync point;
    `cargo xtask crash` also kills real child processes at random times.
  - The fuzzer is the project's own: generators and shrinking in `softshell_core::testing`, and
    targets in `fuzz/`, run by `cargo xtask fuzz-smoke`. Every input that ever failed stays in
    `fuzz/corpus/<target>/` as a regression test.
  - Model-based tests run random operations against the engine and against a `BTreeMap`, and
    compare the results.
- **Consequences:**
  - Good: every sync point gets tested on every OS, and the test tools need no dependency.
  - Bad: the fuzzer has no coverage guidance, so it finds deep bugs more slowly than libFuzzer.
- **Alternatives considered:** `cargo fuzz` (third party, and needs nightly Rust); process kills
  alone (miss most sync points).
- **Revisit when:** M8.1 shows the fuzzer finding no new failure in a week of runs while a
  decoder has known uncovered branches.

## ADR-0019 — Concurrency: standard-library threads only; no async runtime

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** An embedded engine runs on the caller's threads plus a few background threads.
  Async runtimes such as Tokio are third party, and without a network server nothing waits on
  thousands of sockets.
- **Decision:** the engine uses `std::thread`, `Mutex`, `Condvar`, channels, and atomics. Caller
  threads run transactions; one flush thread, a configured number of compaction threads, and one
  maintenance thread run in the background. `docs/01-architecture.md` lists the threads and the
  lock order.
- **Consequences:**
  - Good: no runtime to embed, and stack traces that make sense.
  - Bad: an async application calls the engine from a blocking-task pool.
- **Alternatives considered:** an async API over a runtime of our own (much more code for no
  benefit without a server).
- **Revisit when:** a network server is scheduled from the backlog.

## ADR-0020 — No encryption at rest in the first release

- **Status:** Accepted (the user approved it with the blueprint, 2026-12-02)
- **Date:** 2026-12-02
- **Context:** Encrypting database files, or authenticating them against tampering, needs an
  authenticated cipher such as AES-GCM and key management. The standard library has no
  cryptography, homemade cryptography is a well-known source of vulnerabilities, and a third-party
  crate needs an exception (ADR-0002).
- **Decision:** the first release doesn't encrypt or authenticate its files. Filesystem
  permissions and OS or disk encryption, such as LUKS, FileVault, or BitLocker, protect data at
  rest. `SECURITY.md` keeps reading or changing the database directory out of scope.
- **Consequences:**
  - Good: no cryptographic code to get wrong, and no key management.
  - Bad: someone who can read the directory can read the data, and someone who can write it can
    change data without detection, as long as the checksums still match.
- **Alternatives considered:** a cryptography crate under the exception process (the user hasn't
  approved one); homemade AES (ruled out by `.claude/rules/dependencies.md`).
- **Revisit when:** a user must store data on a disk without OS encryption, or a contract requires
  encryption at rest.

## ADR-0021 — Reserve the crate names on crates.io with empty 0.1.0 crates, published from a tag

- **Status:** Accepted (the user's choice, 2026-12-02)
- **Date:** 2026-12-02
- **Context:**
  - The plan had M8.5, the release pipeline, check that every crate name is free on crates.io,
    and the maintainer reserve the names by hand before the first release. crates.io gives each
    name to whoever publishes it first.
  - On 2026-12-02 `cargo search softshell` found none of the workspace's names taken. The bare
    name `softshell`, which the command uses, belongs to an unrelated crate at 0.0.2.
  - The workspace's 13 crates exist as stubs since M0.1, at version 0.1.0. crates.io takes 5 new
    crates at once, then one each 10 minutes.
  - crates.io's usage policy lets it delete a crate that "exists only to reserve a name for a
    prolonged period of time" without real development behind it, usually after asking the owner
    to justify it.
  - The maintainer's Nadir project publishes its crates from a tag with `make release` and a
    `release.yml` workflow.
- **Decision** (the user chose "the 10 user-facing crates" over all 12 `softshell` names on
  2026-12-02, and asked for version 0.1.0, a tag-triggered workflow, and a `make release` like
  Nadir's):
  - Publish `softshelldb`, the eight `softshell-*` libraries, and `softshell-cli` to crates.io
    as empty 0.1.0 crates, to hold their names. `xtask`, `softshell-bench`, and `softshell-fuzz`
    keep `publish = false`.
  - `.github/workflows/release.yml` publishes every workspace member without `publish = false`
    when a `v<version>` tag is pushed. Its gate checks that the tag names the workspace's version
    and is on `main`, and runs the checks that `CONTRIBUTING.md` lists. Its `crates` job runs
    `cargo publish --workspace` in the `crates-io` environment with `CARGO_REGISTRY_TOKEN`, leaves
    out the crates crates.io already has, and waits out the new-crate limit.
  - `make release VERSION=v<version>` checks the version and `main` the way the gate does, then
    tags `HEAD` and pushes the tag. Only the maintainer runs it.
- **Consequences:**
  - Good: no one else can take the names. The release workflow runs from the first version, so
    M8.5 extends a workflow that has already worked instead of writing one.
  - Bad: version 0.1.0 of each crate stays empty forever, so the first version with code is
    0.1.1 or later. Each crate now needs the crates.io metadata and the `README.md` that
    `.claude/rules/rust.md` asks of published crates. Anyone who can push a `v*` tag can start a
    publish, so the `crates-io` environment and a tag ruleset must restrict that. If the project
    stalled, crates.io could delete the empty crates.
  - Follow-up: the maintainer creates the token and the environment and runs `make release
    VERSION=v0.1.0` (M0.9). Once M0.8 adds CI, the gate can check that CI passed instead of
    running the checks itself.
    M8.5 adds the binaries, `cargo xtask ci`, and the GitHub release. Once every crate exists,
    crates.io's trusted publishing can replace the token.
- **Alternatives considered:**
  - Publish once by hand with `cargo publish` from the maintainer's machine: no secret on GitHub,
    but nothing repeatable for later releases.
  - Wait for M8.5: the names stay open to anyone until then.
  - Placeholders at 0.0.0, which would keep 0.1.0 for the first code: the user chose 0.1.0.
  - Also publish `softshell-bench` and `softshell-fuzz`: they are internal tools that no user
    installs.
- **Revisit when:** crates.io flags or removes a placeholder, or M8.5 builds the rest of the
  release pipeline.

## ADR-0022 — `softshell-bench` gates its use of `OsVfs` on Linux until macOS and Windows have it

- **Status:** Accepted (the user's choice, 2026-12-19)
- **Date:** 2026-12-19
- **Context:**
  - ADR-0003 puts all platform `cfg` in `softshell-platform`. That crate builds `os::OsVfs`, the
    real filesystem, on Linux only, behind `#[cfg(target_os = "linux")]`, until roadmap tasks
    M1.3 and M1.4 build and verify it on macOS and Windows.
  - `softshell-bench` holds two programs that open databases over `OsVfs`: `crash-workload`, from
    M3.8 (process-kill crash runs), and the benchmark harness, from M4.5. Both imported it with no
    `cfg`. Every CI run from commit 5c8142a on 2026-12-15 through 46913ec on 2026-12-19 failed
    `clippy`, `doc`, and `test` on macOS and Windows with `error[E0432]: unresolved import
    softshell_platform::os`.
  - Neither program can do its job over memory. A crash run kills a process, which loses
    everything `MemVfs` holds, and the budgets in `docs/00-overview.md` are measured on a real
    disk.
  - ADR-0003 asks that an exception come with a benchmark on the reference machine that shows
    its gain. This exception is about whether `bench` builds on two of CI's four targets, not
    about speed, so it has no benchmark.
- **Decision** (the user chose this on 2026-12-19 over a new public function in
  `softshell-platform` that returns `OsVfs` where it is built, and over building M1.3 and M1.4
  first):
  - Until `OsVfs` is built on macOS and Windows, `softshell-bench` and `xtask/tests/crash.rs`
    may use `#[cfg(target_os = "linux")]`, and its negation, around their use of `OsVfs` and
    nothing else.
  - Each of the two programs has one such pair: a function `os_vfs` that returns `OsVfs` on
    Linux and `None` elsewhere. On macOS and Windows, a benchmark run, a crash run, and a
    verification exit with code 1 and say they need `OsVfs`. `--help` and command-line errors
    work as they do on Linux.
  - Tests that kill `crash-workload` processes or run `cargo xtask crash` are compiled on Linux
    only. On other targets, tests check the refusal instead.
- **Consequences:**
  - Good: CI's macOS and Windows jobs check, document, and test every crate, `bench` included,
    so a break there shows up. The harness's own tests run on every target, over `MemVfs`.
  - Bad: ADR-0003's rule has an exception, which principle 4 in `docs/01-architecture.md`
    names. Crash runs and benchmarks don't run on macOS or Windows, so no test yet kills a real
    process there, and `cargo xtask crash` on those systems reports its first round as a finding
    whose reason is the refusal.
  - Follow-up: M1.3 widens these `cfg` lines to macOS with the others it widens, and M1.4
    removes them, the refusal tests, and the `NoOsVfs` errors, which ends this exception.
- **Alternatives considered:**
  - `softshell_platform::os_vfs()`, returning `None` where `OsVfs` isn't built: every `cfg` stays
    in `softshell-platform`, but a published crate gains a public function that loses its purpose
    once M1.4 is done, and `xtask`'s tests can't call it without a new edge in the dependency
    matrix.
  - Build `OsVfs` on macOS and Windows first: the real fix, but M1.3 and M1.4 each have open
    "Decide first" questions, and only the CI runners and a virtual machine can check them.
- **Revisit when:** M1.3 or M1.4 builds `OsVfs` on another OS, or a crate other than
  `softshell-bench` needs `OsVfs` before it is built on every target.
