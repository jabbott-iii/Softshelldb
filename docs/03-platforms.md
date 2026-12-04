# 03 — Platforms and durability

This document says which systems softshellDB supports, and what each file operation the engine
needs means on each one. Everything here will be implemented in `softshell-platform` (M1.1–M1.5)
through the standard library only, with no `unsafe` code (ADR-0003). No other crate may depend on
what an OS does with a file (ADR-0005, layered crates; ADR-0006, the supported targets). The
`Vfs` API itself is in [`docs/subsystems/platform.md`](subsystems/platform.md).

## Targets

| Target | CI from M0.8 | Crash tests |
| :- | :- | :- |
| Linux x86_64, glibc 2.31 or later | `cargo xtask ci`, fuzz smoke, and process-kill runs | `FaultVfs` and process kills |
| Linux aarch64, glibc 2.31 or later | `cargo xtask ci` | `FaultVfs` and process kills |
| macOS 13 or later, aarch64 (Apple Silicon) | `cargo xtask ci` | `FaultVfs`; process kills before each release |
| Windows 10 or later, x86_64, MSVC | `cargo xtask ci` | `FaultVfs`; process kills before each release |

- Work lands on Linux first in every milestone, then macOS, then Windows. A task whose remaining
  check needs an OS the session lacks stays unticked, with a `⏳ needs <OS>: <the remaining
  check>` line under it.
- Not supported: 32-bit and big-endian targets, Intel Macs, WebAssembly, mobile OSes, and musl
  (ADR-0006).

## Filesystems

| Supported | Not supported |
| :- | :- |
| ext4, XFS, and Btrfs on Linux; APFS on macOS; NTFS on Windows | NFS, SMB, sshfs, and other network filesystems; FAT and exFAT |

Network filesystems break exclusive locks and often report a sync as done before the data is
stored. The engine can't detect them reliably, so this rule is documented, not enforced: a
database on one may lose data.

## The durability contract

"Durable" means the data survives a power loss: it is on stable storage, not only in the OS page
cache or the drive's volatile write cache. The storage engine needs exactly these operations, and
each one means the same thing on every OS:

| Operation | Meaning | Used for |
| :- | :- | :- |
| `append(file, bytes)` | Writes bytes at the end; not durable until `sync_data` | WAL, manifest, and SST writing |
| `read_at(file, offset, buf)` | Reads at an offset with no shared cursor; safe from many threads | SST blocks |
| `sync_data(file)` | The file's contents so far, and the size needed to read them, are durable | WAL commits, finished SSTs, manifest records |
| `sync_dir(dir)` | A file created, renamed, or removed in `dir` is durable | After creating an SST, a WAL segment, or a manifest |
| `rename_durable(from, to)` | Replaces `to` atomically, and is durable when it returns | `CURRENT` and `IDENTITY` |
| `lock_exclusive(file)` | Fails at once if another process holds the lock | `LOCK` |
| `remove(file)` | Removes a file; not durable until `sync_dir` | Obsolete SSTs and WAL segments |

The storage engine's ordering rules (written, then synced, then referenced) are in
[`docs/subsystems/storage-engine.md`](subsystems/storage-engine.md).

A failed sync is never retried. After a sync error, Linux may have marked the unwritten pages
clean, so a retry can report success for data that never reached the disk. The engine halts
writes until the database is reopened (ADR-0011).

### Linux (M1.2)

- `sync_data` calls `File::sync_data`, which is `fdatasync(2)`. On ext4 and XFS this also flushes
  the drive's write cache when the drive has one.
- `sync_dir` opens the directory with `File::open` and calls `File::sync_all`, which is `fsync(2)`
  on the directory.
- `rename_durable` calls `std::fs::rename`, which is `rename(2)` and atomic, then `sync_dir` on
  the parent, and on the source's parent too when the file moved between directories.
- `lock_exclusive` calls `File::try_lock`, stable since Rust 1.89, which is `flock(2)`. The lock
  belongs to the open file, so a second handle in the same process can't take it either, and
  the OS releases it when the process exits, even when it is killed.
- `read_at` calls `std::os::unix::fs::FileExt::read_exact_at`, which is `pread(2)`. `pread(2)`
  refuses with `EINVAL` a range that ends past `i64::MAX`, the largest file offset, so `OsVfs`
  answers such a read itself with `UnexpectedEof`, the error for any read past the end.
- A probe on 2026-12-02 ran `try_lock`, `write_at`, `read_exact_at`, `sync_data`, and a
  directory `sync_all` under `#![forbid(unsafe_code)]` on Linux 7.2 with Rust 1.99.

### macOS (M1.3)

- `fsync(2)` on macOS doesn't flush the drive's write cache; durability needs
  `fcntl(F_FULLFSYNC)`. The standard library's `sync_all` and `sync_data` are expected to call
  `F_FULLFSYNC` on Apple targets. M1.3 must confirm this in the source of the pinned toolchain's
  standard library before the engine relies on it. If it isn't so, the engine can't reach
  durability on macOS without an `unsafe` exception, and the user decides.
- `sync_dir` opens the directory and calls `sync_all`. M1.3 confirms that `F_FULLFSYNC` on a
  directory succeeds on APFS.
- `rename_durable` calls `std::fs::rename`, then `sync_dir`.
- `F_FULLFSYNC` takes milliseconds on many SSDs; group commit is what makes syncing on every
  commit usable here.

### Windows (M1.4)

- `sync_data` and `sync_all` call `FlushFileBuffers`.
- `sync_dir` opens the directory with `OpenOptionsExt::custom_flags(FILE_FLAG_BACKUP_SEMANTICS)`
  and write access, then calls `sync_all`. M1.4 confirms that this flushes a rename on NTFS.
- `rename_durable` calls `std::fs::rename`, which replaces the target, then `sync_dir`. The
  standard library doesn't ask Windows for a write-through rename, so durability rests on the
  directory flush that M1.4 verifies. If neither works, M1.4 records the result and the user
  decides between an `unsafe` exception and a `CURRENT` file that never needs a rename.
- Every file is opened with read, write, and delete sharing (`OpenOptionsExt::share_mode`), so an
  SST can be deleted while a reader still holds it open, as on Unix.
- `read_at` calls `std::os::windows::fs::FileExt::seek_read`. It moves the handle's file pointer
  as a side effect, which is harmless because the engine never uses the file pointer.
- `lock_exclusive` calls `File::try_lock`, which is `LockFileEx`.

## Randomness

| OS | Source | Task |
| :- | :- | :- |
| Linux and macOS | Open `/dev/urandom` with `std::fs` and read the bytes each request asks for | M1.2 (Linux), M1.3 (macOS) |
| Windows | Hash a counter with a fresh `std::collections::hash_map::RandomState`, whose keys the standard library draws from the OS | M1.4 |

Randomness is used only for the random part of IDs and for the database identity, never for a
secret. Tests inject a seeded PCG32 instead.

## Paths and names

- The database directory's path passes through as an `OsStr`. The engine never changes its case
  or normalizes it.
- File names inside the directory are ASCII and fixed-width, such as `000123.sst`, so they are
  valid on every supported filesystem.
- Keyspace, collection, index, and graph names are UTF-8, 1–128 bytes, with no control
  characters. They live in the catalog and are never used as file names.

## Clocks

- `std::time::SystemTime` gives wall-clock time for IDs and timestamps. A `Clock` trait is passed
  in wherever wall time matters, so tests are deterministic.
- `std::time::Instant` measures durations: stalls, timeouts, and latencies.
- If the wall clock goes backward, an ID generator still never issues a timestamp smaller than its
  last one.

## Per-OS release checklist

M8.3 turns this into the checklist that runs on each OS before every release:

1. `cargo xtask ci` passes.
2. `cargo xtask crash` passes for 10 minutes: process kills, reopens, and history checks.
3. A database created on each other OS, from `tests/fixtures/`, opens and passes `softshell
   check`.
4. A second process that opens an open database fails with the Locked error.
5. Deleting an SST while a reader holds it succeeds, and the reader keeps working.
