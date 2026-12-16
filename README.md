# softshellDB

softshellDB is an embedded NoSQL database engine written in Rust. It
stores **key-value pairs, JSON-like documents, and property graphs** in one
crash-safe storage engine, and one transaction can insert a document with
its index entries, add a graph edge, and update a key, atomically. A
command-line tool, `softshell`, inspects and maintains a database.

It is built from the ground up, with no third-party crates and no `unsafe`
code: its storage engine, codecs, compression, indexes, and test tools are
all in this repository, and it reaches the operating system only through
Rust's standard library.

## Status

**Milestone M0, foundation and guardrails.** The design and the plan
were written again on December 2, 2026, after the earlier code was
removed. Roadmap tasks M0.1 through M0.7, M0.9, M1.1, M1.2, M1.5, M2.1
through M2.5, M3.1 through M3.8, and M4.1 through M4.4 are ticked: the workspace's 13 crates build, pinned to Rust
1.100.1, with no third-party crates and no `unsafe` code. The foundation
crate, `softshell-core`, has every module its spec plans: checked byte
readers, varints, errors, limits, CRC-32C checksums, hashes, a seeded
random number generator, time-ordered IDs, time, logging, metrics, a
command-line parser, and a property-test harness. The codec crate,
`softshell-codec`, has the value model, the JSON and JSONC parsers and
writers, SDOC, the binary format stored documents use, keycode, the key
encoding whose byte order is value order, SLZ, the block compression
format, and record framing, which splits the records of the write-ahead
log and the manifest into checksummed fragments, each binary format with
fixtures that its tests read on every run. Its `record!` macro converts a
plain Rust struct to a `Value` and back, with no serde. `cargo xtask ci`
runs the nine guardrail checks: formatting, Clippy, the docs, the tests,
dependencies, crate layering, license headers, `unsafe` code, and the
feature list. The fuzzer, `softshell-fuzz`, feeds mutated input to the
JSON and JSONC parsers, the SDOC, keycode, and SLZ decoders, the
framing reader, the write-ahead log's segment and batch readers, the
SST block, footer, and file readers, and the manifest, `CURRENT`, and
`IDENTITY` readers for a set time, through
`cargo xtask fuzz-smoke`. The platform crate,
`softshell-platform`, has the `Vfs` trait, the one file interface the
storage engine will use, with an in-memory implementation, an
implementation over the real filesystem on Linux, and a conformance
suite that both pass. On Linux it also reads OS randomness for IDs. For
crash tests, it has `FaultVfs`, which simulates a power loss by keeping
only what was synced, and makes chosen file operations fail. The storage
engine, `softshell-storage`, has its first layer: write batches; the
write-ahead log that records them, whose segments it replays in order
after a crash, refusing a segment from another database or format
version; and the memtable, a copy-on-write B-tree that holds the newest
writes in memory in key order, whose snapshots never change while the
writer goes on. Over them, its write path numbers each commit and makes
it visible only once it is durable under the sync policy it chose,
shares one sync among the commits waiting for it (group commit), and
halts writes after a failed write or sync instead of retrying. It also
writes and reads sorted string table (SST) files, the immutable sorted
files that full memtables are flushed to: checksummed blocks,
compressed where that saves an eighth or more, and a bloom filter that
lets a lookup skip a file that can't hold its key. A reader checks each
block's place in the file and its size before reading it. A background
thread flushes each full memtable to an SST file, and the manifest, a
log of version edits, records which files are live. Opening a database
again recovers every durable commit after a clean close or a crash, and
a second open of the same directory fails while the first holds it.
Reads at a snapshot find a key's value, or walk a range or prefix of keys
forward or in reverse, over an iterator that merges the memtables and
the SST files, and a flush never changes what a snapshot reads. Leveled
compaction merges the SST files level by level, in background threads or
on the committing thread. It drops the versions no snapshot can see, and
compaction filters drop the keys under a dropped prefix, while each
snapshot keeps reading what it read. Backpressure slows commits down,
then stops them, while compaction or the flush thread falls behind, so
level 0 and the memtables waiting in memory stay bounded. A block cache
keeps recently read data blocks in memory, and a table cache keeps
recently used SST files open, each up to a configured limit. A
checkpoint copies a running database, holding exactly the commits
visible when it began, to a directory where it opens as a database. An
integrity check reads every block of every live file while writes go
on, and reports every problem with its file and offset, and stats count
each level's files and bytes, flushes, compactions, WAL syncs, cache
hits, and filter probes. Its
tests crash it with `FaultVfs` at every sync point, under each sync
policy, and check that it recovers a prefix of the commit order holding
every commit promised durable. They also change every byte of a
database's files and check that each change is reported, never read as
data, and check random operations and reopens against a model. A crash
runner, `cargo xtask crash`, kills a real process at random moments while
it commits to a database on disk, then reopens what each kill left and
checks that it holds every acknowledged commit, and exactly the state
after one of the workload's commits, with no problem the integrity
check can find. Its kills land during compactions too. The other
crates are still stubs. The 10 published crates hold their names on
crates.io as empty 0.1.0 crates, released from a version tag by the
release workflow. M0.8, the CI workflow on four runners, waits on its
first run from a pull request. M1.3
and M1.4, the real filesystem on macOS and Windows, wait on M0.8.
M4.5, the benchmark harness, waits on the user's decision about the
budgets for random writes and bulk loads, which the storage engine
misses on the reference machine; it meets the other six budget limits.
Its measurements also reach the trigger for revisiting ADR-0009, the
copy-on-write memtable, which takes most of each commit's time.
The next task is M4.6: the `softshell check`,
`dump`, and `stats` commands.
The design, the decisions behind it, and the task-by-task plan are in
[`docs/`](docs):

- [`docs/00-overview.md`](docs/00-overview.md): goals, non-goals,
  performance budgets, and risks
- [`docs/01-architecture.md`](docs/01-architecture.md): crates, layers,
  the write and read paths, threading, and the API sketch
- [`docs/roadmap.md`](docs/roadmap.md): milestones M0–M8, each task with
  what to do, how to accept it, and how to verify it
- [`docs/decisions.md`](docs/decisions.md): architecture decision records
- [`docs/subsystems/`](docs/subsystems): one spec per subsystem
- [`docs/features.jsonc`](docs/features.jsonc): the features, and which
  tasks build each one

Progress is ticked task by task in [`docs/roadmap.md`](docs/roadmap.md).

## What it will look like

```rust
use softshelldb::prelude::*;

fn main() -> Result<(), softshelldb::Error> {
    let db = Database::open("./data", Options::default())?;

    db.write(|tx| {
        tx.create_collection("notes", CollectionOptions::default())?;
        tx.collection("notes")?.insert(value!({
            "title": "Tide tables",
            "tags": ["ocean"],
            "body": "Low tide is the best time to explore tide pools.",
        }))?;
        Ok(())
    })?;

    let ocean_notes = db.read(|rx| {
        rx.collection("notes")?
            .find(query!({ "tags": "ocean" }))?
            .collect_values()
    })?;
    Ok(())
}
```

This is a sketch from the design; the API will change as it is built.

## Plan at a glance

| Milestone | Delivers |
| :- | :- |
| M0 | Workspace, foundation crate, JSON, guardrail checks, fuzzer, and CI |
| M1 | Durable file I/O on Linux, macOS, and Windows; a fault-injecting filesystem |
| M2 | Binary formats: SDOC documents, order-preserving keys, compression, and log framing |
| M3–M4 | The LSM storage engine, crash tests, compaction, caches, and benchmarks |
| M5 | Serializable transactions and the key-value API |
| M6 | Documents: collections, queries, updates, and secondary indexes |
| M7 | Graphs, and one transaction across all three models |
| M8 | Hardening and the first release |

## Design principles

- **Never lose an acknowledged commit.** Every record and block is
  checksummed; a commit is acknowledged as durable only after its log
  record is synced; crash tests simulate power loss at every sync point.
- **Hostile input never crashes it.** Every decoder is bounded and fuzzed.
- **One engine, three models.** Each data model is a library over the same
  transactions; the facade glues them together.
- **No `unsafe` code.** Every crate forbids it, and the engine reaches the
  OS only through Rust's standard library.
- **Build first.** No third-party crates unless one is impossible to avoid
  (a cryptography library, for example) and the maintainer approves it
  ([dependency policy](docs/02-dependency-policy.md)).

## Platforms

Linux (x86_64 and aarch64), macOS 13 or later on Apple Silicon, and
Windows 10 or later (x86_64), on local filesystems
([details](docs/03-platforms.md)).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Coding agents follow
[AGENTS.md](AGENTS.md); Claude Code also reads [CLAUDE.md](CLAUDE.md).

## Security

Report vulnerabilities privately, as [SECURITY.md](SECURITY.md) describes.

## License

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
