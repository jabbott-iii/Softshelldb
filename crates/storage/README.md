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

Version 0.1.0 is an empty placeholder that holds this name on crates.io. It contains no code.
The repository is ahead of it: it has the engine's first layer (roadmap task M3.1). Sequence
numbers and internal keys sort the versions of each user key newest first. A `WriteBatch` holds
puts and deletes that commit together, bounded in size. The write-ahead log (WAL) is a series of
segment files of checksummed records: `SegmentWriter` appends batches to a segment, and `Replayer`
reads the segments back in order after a crash. It refuses a segment from another database or of
another format version, and tells a torn tail, which a crash leaves at the end of the newest
segment, apart from corruption. The memtable (roadmap task M3.2) holds the newest writes in memory
in key order, in a copy-on-write B-tree: a snapshot of it costs one reference-count increment and
never changes while the writer goes on. The write path (roadmap task M3.3) numbers each commit,
writes it to the WAL and the memtable, and makes it visible only once it is durable, under a sync
policy each commit chooses: `Always` syncs before the commit returns, with one sync shared by every
commit waiting for it (group commit), `Interval` syncs within a set time, and `Never` leaves
syncing to close. A failed write or sync halts writes instead of retrying. Sorted string tables
(SSTs, roadmap task M3.4) are the immutable, checksummed files that full memtables will be flushed
to: `TableWriter` writes one, and `Table` opens it, checks every block's place and size before
reading it, and finds a key's newest version or walks a range. Each file's bloom filter lets a
lookup skip it when it can't hold the key. Flushing and recovery (roadmap task M3.5) write each
full memtable to an SST file on a background thread and record the live files in the manifest, a
log of version edits. Opening a database again recovers every durable commit after a clean close
or a crash, and a second open of the same directory fails while the first holds it. Reads come with
the rest of milestone M3, and compaction with M4, and a later version will be the first published
with code. The
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Nothing to use yet: don't depend on version 0.1.0.

## Documentation

- The API reference: [docs.rs/softshell-storage](https://docs.rs/softshell-storage)
- The design: [`docs/subsystems/storage-engine.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/storage-engine.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/storage/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/storage/NOTICE).
