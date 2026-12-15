# softshell-storage

`softshell-storage` will be softshellDB's storage engine: a log-structured merge tree (LSM tree)
that keeps ordered byte keys and values on disk, with a write-ahead log, atomic write batches,
snapshots, and durable commits.

It is part of [softshellDB](https://github.com/jabbott-iii/softshellDB), an embedded NoSQL database
engine in Rust for key-value, document, and graph data, built with no third-party crates and no
`unsafe` code. Applications won't use this crate directly. They will depend on
[`softshelldb`](https://crates.io/crates/softshelldb), which builds on it and re-exports what
callers need.

## Status

Version 0.2.0 is the first version with code, and its API will change before 1.0. It has the
engine's write path and recovery:

- Sequence numbers and internal keys sort the versions of each user key newest first. A
  `WriteBatch` holds puts and deletes that commit together, bounded in size (roadmap task M3.1).
- The write-ahead log (WAL) is a series of segment files of checksummed records. `SegmentWriter`
  appends batches to a segment, and `Replayer` reads the segments back in order after a crash. It
  refuses a segment from another database or of another format version, and tells a torn tail,
  which a crash leaves at the end of the newest segment, apart from corruption (M3.1).
- The memtable holds the newest writes in memory in key order, in a copy-on-write B-tree: a
  snapshot of it costs one reference-count increment and never changes while the writer goes on
  (M3.2).
- `Storage`, the write path, numbers each commit, writes it to the WAL and the memtable, and makes
  it visible only once it is durable, under a sync policy each commit chooses: `Always` syncs
  before the commit returns, with one sync shared by every commit waiting for it (group commit),
  `Interval` syncs within a set time, and `Never` leaves syncing to close. A failed write or sync
  halts writes instead of retrying (M3.3).
- Sorted string tables (SSTs) are the immutable, checksummed files that full memtables are flushed
  to. `TableWriter` writes one, and `Table` opens it, checks every block's place and size before
  reading it, and finds a key's newest version or walks a range. Each file's bloom filter lets a
  lookup skip it when it can't hold the key (M3.4).
- A background thread writes each full memtable to an SST file, and the manifest, a log of version
  edits, records the live files. Opening a database again recovers every durable commit after a
  clean close or a crash, and a second open of the same directory fails while the first holds it
  (M3.5).

After the 0.2.0 release, the repository added reads through `Storage`: a key's value at a snapshot,
and range scans in either direction over every memtable and SST file (M3.6). It also added leveled
compaction, which merges SST files level by level in background threads or on the committing
thread, drops the versions no snapshot can see, and, through compaction filters, a dropped key
prefix's data; `Storage::compact_range` compacts a range on demand (M4.1). Backpressure slows
commits down, then stops them, while compaction or the flush thread falls behind, and
`Storage::stats` counts each stall (M4.2). A block cache keeps data blocks already read and
checked, and a table cache keeps SST files open, so a read that needs them again reads nothing
from the files (M4.3). `Storage::checkpoint` writes a copy that opens as a database and holds
exactly the commits visible when it began; `Storage::check` reads every block of every live file
and reports every problem with its file and offset; and `Storage::stats` counts each level's
files and bytes, flushes, compactions, WAL syncs, cache hits, and bloom filter probes, with write
and space amplification (M4.4). The next release will publish them. The repository's
tests crash the engine at every sync point and change every byte of its files (M3.7), and its
crash runner kills a real process during commits, flushes, and compactions (M3.8). Version 0.2.0
shipped before any of these crash tests ran, so don't keep data in it that you can't lose. Version
0.1.0 is an empty placeholder that held this name on crates.io. The
[changelog](https://github.com/jabbott-iii/softshellDB/blob/main/CHANGELOG.md) lists what each
version contains, and the
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Until `softshelldb` has code, you can try this crate on its own. Add it to `Cargo.toml`, with
`softshell-core` for `Limits` and `softshell-platform` for the filesystem:

```toml
[dependencies]
softshell-core = "0.2.0"
softshell-platform = "0.2.0"
softshell-storage = "0.2.0"
```

Committing a batch, closing the database, and recovering it:

```rust
use std::path::Path;
use std::sync::Arc;

use softshell_core::limits::Limits;
use softshell_platform::mem::MemVfs;
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::db::{Storage, StorageOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let vfs = Arc::new(MemVfs::new());
    let dir = Path::new("db");

    let storage = Storage::open(vfs.clone(), dir, StorageOptions::default())?;
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    batch.put(b"tide", b"high")?;
    batch.delete(b"moon")?;

    // `write` returns once the commit is synced, and it is then visible.
    let last = storage.write(batch, SyncPolicy::Always)?;
    assert_eq!(storage.snapshot().sequence(), last);
    storage.close()?;

    // Opening the directory again recovers every durable commit.
    let storage = Storage::open(vfs, dir, StorageOptions::default())?;
    assert_eq!(storage.snapshot().sequence(), last);
    storage.close()?;
    Ok(())
}
```

On Linux, `softshell_platform::os::OsVfs` puts the database on the real filesystem instead.

- One `Storage` at a time may hold a directory: a second open fails with `StorageError::Locked`.
  Close it with `Storage::close`, which syncs every commit; dropping it does the same but can only
  log an error.
- After a failed WAL write, sync, or flush, every later commit returns `StorageError::Halted`, and
  the engine never retries. Reopen the database to recover.
- Open a database with limits at least as large as those it was written with, or replay fails with
  `StorageError::Limit`.
- While compaction or the flush thread falls behind, a commit waits for it, with no bound unless
  `StorageOptions::stall_timeout` sets one. A commit that runs out of time returns
  `StorageError::Stalled` and writes nothing.
- Reads keep up to `StorageOptions::block_cache_bytes` of data blocks (64 MiB by default) in
  memory, and up to `StorageOptions::max_open_files` SST files open (1,000 by default). Set either
  to 0 to turn its cache off.

"Using it safely" in the API reference lists the rest.

## Features

- `dev`, off by default: checks and counters for the engine's own tests. It adds
  `MemTable::node_counts`, the nodes the memtable's inserts create, and a check of the level
  invariants after every flush and compaction installs its files, which panics on a broken one.
  Leave it off in release builds.

## Platforms

`Storage` reaches files only through the `Vfs` trait of `softshell-platform`. In version 0.2.0,
that crate's `OsVfs`, over the real filesystem, exists on Linux only, so on macOS and Windows the
engine runs over `MemVfs` alone until roadmap tasks M1.3 and M1.4.

## Documentation

- The API reference: [docs.rs/softshell-storage](https://docs.rs/softshell-storage)
- The design: [`docs/subsystems/storage-engine.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/storage-engine.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/storage/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/storage/NOTICE).
