# Changelog

This file lists what each release of softshellDB's crates added, changed, fixed, and fixed for
security, newest first, with every on-disk format change and its new version number. Every published crate shares
one version, and before 1.0 a minor version (`0.x`) may break the Rust API. "Version numbers" and
"On-disk format compatibility" in [`docs/05-release.md`](docs/05-release.md) give the rules.

## 0.2.0 — December 6, 2026

The first version with code. Four crates have it: `softshell-core`, `softshell-codec`,
`softshell-platform`, and `softshell-storage`. The other six, `softshelldb`, `softshell-expr`,
`softshell-txn`, `softshell-documents`, `softshell-graph`, and `softshell-cli`, are still empty.
Applications are meant to depend on `softshelldb` alone once it has code, from roadmap task M5.4;
until then, these crates are for trying the parts that exist. Each needs Rust 1.100.1 or later.

### Added

- `softshell-core`, the foundation every other crate builds on:
  - `ByteReader` and `ByteWriter`, byte cursors whose every read is checked, so truncated or
    hostile input is an error that names its byte offset, never a panic
  - variable-length integers (varints), read and written in one canonical form, with every size
    they declare checked against a limit before it sizes an allocation
  - `Limits`, the sizes, depths, and counts that every decoder checks
  - CRC-32C checksums, a hash whose output never changes, and `Pcg32`, a seeded random number
    generator that gives the same sequence on every target
  - `Id`, a 128-bit identifier whose bytes, number, and text sort in the same order, with an
    `IdGenerator` that issues them in strictly increasing order
  - timestamps, a clock, and conversion to and from RFC 3339 text
  - logging, lock-free metrics, a command-line parser, and a property-test harness that prints
    the seed to replay a failure
- `softshell-codec`, the formats softshellDB reads and writes:
  - `Value`, JSON-like data that also holds bytes, timestamps, and IDs, with one order across
    every type, and the `value!` macro
  - JSON and JSONC (JSON with comments and trailing commas) parsers, which check every size
    against `Limits`, and a JSON writer, with extended JSON for the types JSON lacks
  - SDOC, the binary encoding of stored documents, with one encoding per value and a reader for
    one top-level field
  - keycode, which encodes a tuple of values, each ascending or descending, so that the bytes sort
    as the tuples do
  - SLZ, a block compression format whose decoder checks the decompressed length against a limit
    before it allocates
  - record framing, which splits log records into checksummed fragments within 32 KiB blocks, and
    tells a torn tail, which a crash leaves at the end of the newest file, apart from corruption
  - `ToValue`, `FromValue`, and the `record!` macro, which convert a plain Rust struct to a
    `Value` and back without serde
- `softshell-platform`, the only crate that touches files and the operating system:
  - the `Vfs` trait (a virtual filesystem: the file operations the storage engine needs), and a
    conformance suite that every implementation passes
  - `MemVfs`, which keeps files in memory
  - on Linux, `OsVfs` over the real filesystem, with the durability that
    [`docs/03-platforms.md`](docs/03-platforms.md) specifies, and `OsEntropy`, which reads OS
    randomness for IDs
  - with the `fault-injection` feature, `FaultVfs`, which simulates a power loss by keeping only
    what was synced, and makes chosen file operations fail
- `softshell-storage`, the write path and recovery of the storage engine, a log-structured merge
  tree (LSM tree) that logs each write, keeps the newest writes in memory, and writes them to disk
  as sorted files that are never changed in place:
  - `WriteBatch`, puts and deletes that commit together, and the write-ahead log (WAL), whose
    segments are replayed in order after a crash
  - the memtable, a copy-on-write B-tree that holds the newest writes in key order, whose
    snapshots never change while the writer goes on
  - `Storage`, the write path: it numbers each commit, makes it visible only once it is durable
    under the sync policy the commit chose, shares one sync among the commits waiting for it
    (group commit), and halts writes after a failed write or sync instead of retrying
  - sorted string table (SST) files, the immutable sorted files that full memtables are flushed
    to, with checksummed blocks and a bloom filter that lets a lookup skip a file that can't hold
    its key
  - flushing, on a background thread that writes each full memtable to an SST file, and the
    manifest, a log of which SST files are live
  - recovery when a database is opened again, which brings back every durable commit after a
    clean close or a crash, and a lock that makes a second open of the same directory fail while
    the first holds it

### On-disk formats

This release writes the first version of each format it uses:

| Format | Marker | Version |
| :- | :- | :- |
| WAL segment (`*.wal`) | `SWAL`, in the segment header | 1 |
| SST file (`*.sst`) | `SSST`, in the footer | 1 |
| Manifest (`MANIFEST-*`) | `SMAN`, in its first record | 1 |
| `CURRENT` | The first line, `softshell CURRENT 1` | 1 |
| `IDENTITY` | `SIDN` | 1 |
| Record framing, in the WAL and the manifest | The WAL's and the manifest's own versions | 1 |
| SDOC value encoding | A version byte, `0x01` | 1 |
| SLZ compressed block | The compression type in each SST block's trailer, and the SST format version | 1 |
| keycode and the value order | The manifest's `formats` field | 1 |

### Not yet in this release

- `Storage` commits and recovers, but reading a key back through it, and range scans, come with
  roadmap task M3.6. Compaction, which merges SST files, comes with M4.1.
- `OsVfs` and `OsEntropy` exist on Linux only. On macOS and Windows the crates build and pass
  their tests, but the only filesystems are `MemVfs` and `FaultVfs` until M1.3 and M1.4.
- The crash tests at every sync point (M3.7) and by killing processes (M3.8), the long fuzz runs
  (M8.1), and the per-OS release checklist (M8.3) haven't run. Don't keep data in this release
  that you can't lose.

## 0.1.0 — December 3, 2026

Empty placeholders that hold the 10 crate names on crates.io: `softshelldb`, `softshell-core`,
`softshell-platform`, `softshell-codec`, `softshell-storage`, `softshell-expr`, `softshell-txn`,
`softshell-documents`, `softshell-graph`, and `softshell-cli` (ADR-0021, reserve the crate names
on crates.io). They contain no code.
