# 00 — Overview

## Purpose

softshellDB is an embedded NoSQL database engine written in Rust. An application links the
`softshelldb` library and stores three data models in one crash-safe storage engine, the way it
would link SQLite or RocksDB:

| Model | What it gives the caller |
| :- | :- |
| Key-value | Ordered keyspaces: get, put, delete, and range and prefix scans |
| Documents | Collections of JSON-like documents, secondary indexes, query documents, and updates |
| Graph | Property graphs: nodes, labeled directed edges, neighbor queries, traversals, and shortest paths |

One transaction can change all three at once: insert a document, add a graph edge that points to
it, and update a key, atomically (ADR-0001, one engine for three models). A command-line tool,
`softshell`, inspects, checks, and maintains a database.

It is for Rust developers who need an embedded store with documents and graphs and who care more
about not losing data than about the last few percent of speed.

The rule that shapes the rest: **never lose an acknowledged commit, and never trust a byte from
disk or a caller.** Safety and correctness come first; speed comes next, measured against the
budgets below and never assumed.

## Goals

1. An acknowledged commit survives a process crash or a power loss on every supported OS. The
   crash tests in M3.7 and the process-kill runs in M3.8 check this at every sync point.
2. One transaction covers key-value, document, and graph data, checked by the cross-model tests in
   M7.4.
3. The workspace contains no `unsafe` code (ADR-0003), checked by `cargo xtask unsafe` from M0.6.
4. No input, from a file or from a caller, causes a panic, a hang, or an allocation past the
   configured `Limits` (ADR-0017). Every decoder has a fuzz target (M0.7, M8.1).
5. The engine meets every budget below on the reference machine, enforced by benchmarks that fail
   when a budget is missed (M4.5).
6. The workspace depends on no crate from outside it (ADR-0002), checked by `cargo xtask deps`
   from M0.6.

## Non-goals

- A network server, a wire protocol, or a client (ADR-0001). They are in the backlog with a
  trigger.
- Time-series, full-text search, and vector search as data models (ADR-0001).
- Distributed operation: replication, sharding, or consensus (ADR-0001).
- SQL, joins beyond graph traversals, regular expressions in queries, and scripting or stored
  procedures (ADR-0001, ADR-0014: queries are documents parsed into a typed tree).
- `unsafe` code, and with it memory-mapped files, `io_uring`, and SIMD intrinsics (ADR-0003).
- 32-bit targets, WebAssembly, `no_std`, mobile OSes, and network filesystems such as NFS and SMB
  (ADR-0006, the supported targets).
- Encryption at rest and tamper-proof files (ADR-0020). OS or disk encryption covers data at
  rest.

## Budgets

These are targets, not measurements, except where a row says it was measured. Each one becomes a
pass-or-fail benchmark in the task named, on the reference machine.

**Reference machine** (the user's choice on 2026-12-02): a laptop with an Intel Core i7-11800H
(8 cores, 16 threads, 24 MiB L3 cache), 15 GiB of RAM, and a Kingston OM8PDP3512B-AI1 NVMe drive,
running Linux 7.2 with ext4 on LVM on LUKS (disk encryption). Laptop clock scaling adds noise, so
each benchmark repeats its runs and compares the median; M4.5 records the run settings.

| Budget | Target | Measured in |
| :- | :- | :- |
| Point read, key in the block cache | p50 ≤ 5 µs, and ≥ 300,000 reads/s on one thread | M4.5 |
| Random writes, 100-byte values, no sync per commit | ≥ 200,000 writes/s | M4.5 |
| Durable commits, sync on every commit, 16 committing threads | ≥ 5,000 commits/s | M5.3 |
| Bulk load of sorted keys | ≥ 100 MB/s | M4.5 |
| Open after a crash with a 64 MiB WAL | ≤ 2 s | M4.5 |
| Space amplification at steady state | ≤ 1.3 × the live data | M4.5 |
| Write amplification | ≤ 15 × the bytes written by callers | M4.5 |
| Software CRC-32C, one thread | ≥ 1.4 GB/s (1.56–1.59 GB/s measured on 2026-12-02 with the pre-reset code) | M4.5 |
| Indexed equality `find`, 1 result among 1,000,000 documents, cache warm | p50 ≤ 50 µs | M6.5 |
| Graph 2-hop neighbors, average degree 20, cache warm | p50 ≤ 1 ms | M7.2 |
| Memory | Bounded by the configured block cache, memtables, and per-query limits | Every milestone |
| `softshell` binary, release build | ≤ 10 MB on each platform | M8.5 |

"p50" is the median latency: half of the operations finish faster. "Cache warm" means the data
was read once before the timed run.

## Assumptions

Revisit these if any turns out to be wrong.

- One or two engineers build the project, with a coding agent doing much of the work under review.
- The data fits on one machine's local disk, and the hot part of it fits in memory most of the
  time.
- Storage is an SSD. Spinning disks work, but no budget covers them.
- A document is at most 16 MiB and a key at most 8 KiB, the defaults in `Limits`.
- One writer at a time is fast enough, because commits are short and group commit shares one
  sync among every waiting commit (ADR-0010, single-writer transactions).
- Every supported target is 64-bit and little-endian. File formats still state their byte order.
- The standard library's sync calls reach the disk: `sync_all` and `sync_data` issue
  `F_FULLFSYNC` on macOS and `FlushFileBuffers` on Windows. M1.3 and M1.4 verify this for the
  pinned toolchain.
- `File::try_lock` keeps a second process from opening the same database directory on every
  supported OS. M1.2–M1.4 verify this.

## Scope estimate

Sizes are rough line counts for planning, tests included, not commitments: S is under 1,000
lines, M is 1,000–3,000, L is 3,000–6,000, and XL is over 6,000.

| Area | Size | Why |
| :- | :- | :- |
| `core` | M | Byte readers, varints, CRC-32C, hashes, PCG32, IDs, clock, logging, metrics, CLI parser, and the test harness, ported from before the reset |
| `platform` | M | The `Vfs` trait, the OS implementation on three OSes, an in-memory one, and the fault-injecting one |
| `codec` | L | `Value`, JSON and JSONC, SDOC, keycode, SLZ compression, record framing, and typed conversions |
| `storage` | XL | WAL, memtable, SST files, manifest, recovery, iterators, compaction, caches, checkpoints, and checks |
| `txn` | M | Keyspaces, snapshots, the single writer, and the commit pipeline |
| `expr` | M | Paths, the query-document parser, the evaluator, and update operators |
| `documents` | L | Collections, `find`, updates, secondary indexes, and the planner |
| `graph` | M | Nodes, edges, adjacency keys, traversals, and shortest paths |
| `softshelldb` | M | `Database`, the catalog, the three model APIs, maintenance, and stats |
| `cli` | M | `check`, `dump`, `stats`, the REPL, import and export, and graph commands |
| `xtask`, `bench`, and `fuzz` | L | Guardrail checks, the fuzzer, the crash harness, and benchmark workloads |

## Top risks and mitigations

| Risk | Mitigation |
| :- | :- |
| A crash at the wrong moment loses an acknowledged commit | Checksums on every record and block (ADR-0016); `FaultVfs` crashes at every sync point and process kills (ADR-0018); `softshell check`; the storage review checklist in `docs/04-quality.md` |
| An OS's sync, rename, or lock behaves differently than assumed | All OS behavior lives in `softshell-platform` and is specified per OS in `docs/03-platforms.md`; M1.2–M1.4 verify it, and CI runs the conformance suite on each OS |
| Safe Rust alone can't reach a budget | Each budget is measured in M4.5 and later tasks; an `unsafe` exception needs an ADR with the benchmark (ADR-0003); the backlog holds hardware CRC-32C with its trigger |
| The single writer becomes the bottleneck | Group commit and commit pipelining; M5.3 measures time waiting for the writer lock; concurrent writers are in the backlog with a trigger (ADR-0010) |
| Hostile files or caller input crash or exhaust the engine | `Limits` on every decoder and query, denied indexing and overflow lints in decoders, and a fuzz target per decoder (ADR-0017) |
| An on-disk format change strands existing databases | Every file type has a magic number and a version; fixtures of every version stay in `tests/fixtures/` (ADR-0016) |
| Writing everything in-house takes longer than planned | The foundation is ported from commit `0460966`, whose tests pass (ADR-0002); the scope is three models, not six (ADR-0001) |
