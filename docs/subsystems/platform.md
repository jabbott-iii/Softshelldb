# Subsystem: `softshell-platform`

`softshell-platform` is the only crate that touches files and the OS. It defines the `Vfs` trait
(a virtual filesystem: the small set of file operations the storage engine needs) and three
implementations of it: `OsVfs` over the real filesystem, `MemVfs` in memory, and `FaultVfs`, which
simulates crashes and I/O errors. It also supplies OS-seeded randomness for IDs. It guarantees
that each operation means the same thing on Linux, macOS, and Windows, as `docs/03-platforms.md`
specifies, and it does all of this through the Rust standard library with no `unsafe` code.
ADR-0003 (no `unsafe` code; OS access through the standard library only) shapes the whole
crate, ADR-0006 (64-bit Linux, macOS, and Windows on local filesystems) sets its targets,
ADR-0011 (a commit is visible only after it is durable; a failed sync halts writes) sets what a
sync error means, and ADR-0018 (a fault-injecting filesystem, process kills, and our own fuzzer)
calls for `FaultVfs`. M1.1–M1.5 build it.

## Why a `Vfs` trait over the standard library

The storage engine's promise, that an acknowledged commit survives a crash, rests on a handful of
operations: append, sync, positional read, durable rename, directory sync, and an exclusive lock.
Putting them behind one trait does three things:

- All platform `cfg` and every OS-specific standard-library call live in one crate, so the
  storage engine has one meaning per operation to reason about. Until M1.3 and M1.4 build
  `OsVfs` on macOS and Windows, `softshell-bench` and `xtask/tests/crash.rs` also gate their use
  of it on Linux (ADR-0022).
- `FaultVfs` can stand in for the disk and simulate a crash at every sync point, which no test
  over a real disk can do.
- `MemVfs` runs the engine and the model tests in memory, fast and without temporary files.

Before the reset, a `softshell-sys` crate declared Windows functions the standard library lacked,
which needed `unsafe`. ADR-0003 removes it. A probe on December 2, 2026 (Rust 1.99, Linux, under
`#![forbid(unsafe_code)]`) showed `File::try_lock`, `write_at`, `read_exact_at`, `sync_data`, and
`sync_all` on a directory all work from safe code. What this gives up: memory-mapped files,
`io_uring`, direct I/O, and any OS call the standard library doesn't wrap. M1.3 and M1.4 verify
what the standard library does on macOS and Windows before the engine relies on it.

## The `Vfs` trait

Built in M1.1 as described here, in the modules `vfs` (the traits, `FileLock`, and `OpKind`) and
`error` (`VfsError`). The code adds a provided `is_empty` to both handle traits.

```rust
pub trait Vfs: Send + Sync + 'static {
    fn create_new(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError>; // fails if it exists
    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError>;
    fn open_read(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>, VfsError>;
    fn remove(&self, path: &Path) -> Result<(), VfsError>;
    fn rename_durable(&self, from: &Path, to: &Path) -> Result<(), VfsError>;
    fn sync_dir(&self, dir: &Path) -> Result<(), VfsError>;
    fn create_dir_all(&self, dir: &Path) -> Result<(), VfsError>;
    fn list_dir(&self, dir: &Path) -> Result<Vec<OsString>, VfsError>; // sorted
    fn file_size(&self, path: &Path) -> Result<u64, VfsError>;
    fn lock_exclusive(&self, path: &Path) -> Result<FileLock, VfsError>; // fails at once if held
}

pub trait WritableFile: Send {
    fn append(&mut self, bytes: &[u8]) -> Result<(), VfsError>;
    fn sync_data(&mut self) -> Result<(), VfsError>;
    fn len(&self) -> u64;
}

pub trait RandomAccessFile: Send + Sync {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VfsError>;
    fn len(&self) -> u64;
}
```

- Writable files are append-only: the engine never overwrites a byte it wrote (ADR-0007, an LSM
  tree whose files never change once written).
- `read_exact_at` has no shared file position, so many threads may call it on one file at once.
- Nothing is durable until `sync_data`. A created, renamed, or removed file is durable only
  after `sync_dir` on its directory. On NTFS the metadata journal may make it durable sooner;
  `FaultVfs`'s `Ntfs` profile models that, and the engine never relies on it.
- `sync_data` makes every byte appended to the file durable, through this handle or any other,
  because the OS's sync acts on the file rather than on the handle. So one thread may sync through
  a second handle while another appends through the first, as the storage engine's group commit
  does from M3.3. `FaultVfs` models it, and M1.3 and M1.4 check it on macOS and Windows.
- `VfsError` names the operation that failed, as an `OpKind`, and its path, plus the target of a
  rename. It keeps the OS's `io::Error` as its source, so the OS error code isn't lost, and
  `kind()` returns `VfsErrorKind::Io` with the `io::ErrorKind`. A lock already held is its own
  kind, `VfsErrorKind::Locked`, which the facade reports as the Locked error.
- `lock_exclusive` creates the file, empty, if it doesn't exist, because a new database has no
  `LOCK` file yet. It fails at once if any other handle holds the lock, in another process or in
  this one. `FileLock` releases the lock when dropped.
- `WritableFile::len` is the file's size when the handle opened it plus what that handle
  appended. `RandomAccessFile::len` is the size when the file was opened for reading; reads past
  it still succeed if the file has grown, as on the OS, but the engine opens a file for reading
  only after it has finished writing it.
- `read_exact_at` fails with `UnexpectedEof` when the file ends before the buffer is full, and
  an empty buffer succeeds at any offset, as the standard library's `read_exact_at` does.
- `rename_durable` reports a failed rename as `OpKind::RenameDurable`, with both paths. If the
  rename succeeds and the directory sync after it fails, the error is the sync's, `OpKind::SyncDir`
  with the directory, because the file already has its new name; only its durability is in doubt.
  The engine treats it as any other failed sync and halts writes (ADR-0011).

## `OsVfs`: the real filesystem

M1.2 built `OsVfs` on Linux, in the module `os`, as this section describes; M1.3 brings it to
macOS, and M1.4 to Windows. Until then, the module is compiled on Linux only.
`docs/03-platforms.md` holds the durability contract per OS; this table names the
standard-library call behind each operation.

| Operation | Linux and macOS | Windows |
| :- | :- | :- |
| `append` | `File::write_all` on a file opened for append | The same |
| `sync_data` | `File::sync_data` | `File::sync_data` |
| `read_exact_at` | `std::os::unix::fs::FileExt::read_exact_at` | A loop over `std::os::windows::fs::FileExt::seek_read` |
| `sync_dir` | `File::open(dir)`, then `sync_all` | Open the directory with `OpenOptionsExt::custom_flags(FILE_FLAG_BACKUP_SEMANTICS)`, then `sync_all` |
| `rename_durable` | `std::fs::rename`, then `sync_dir` of the parent | `std::fs::rename`, then `sync_dir` of the parent |
| `lock_exclusive` | `File::try_lock` on `LOCK` | `File::try_lock` on `LOCK` |

- **Linux (M1.2):** `sync_data` is `fdatasync(2)` and a directory's `sync_all` is `fsync(2)` on
  the directory, the behavior the probe on December 2, 2026 exercised. The code settles three
  details the table leaves open:
  - `read_exact_at` checks the range first. `pread(2)` refuses a range that ends past `i64::MAX`,
    the largest file offset, with `EINVAL`, which the standard library reports as `InvalidInput`.
    No file reaches that far, so `OsVfs` fails such a read with `UnexpectedEof` without calling
    the OS, as `MemVfs` does.
  - `rename_durable` syncs the target's directory and, when the source is in another directory,
    the source's too. A relative path with one component, such as `CURRENT`, is in `.`, the
    working directory.
  - `lock_exclusive` opens the file for writing, creating it if needed but never truncating it,
    and calls `File::try_lock`, which is `flock(2)` with `LOCK_EX | LOCK_NB`. An `flock` lock
    belongs to the open file, so it also excludes a second handle in the same process, and the
    OS releases it when the process exits, however it exits.
- **macOS (M1.3):** plain `fsync(2)` on macOS doesn't flush the drive's cache, so durability needs
  `fcntl(F_FULLFSYNC)`. The plan relies on the standard library's `sync_all` and `sync_data`
  issuing `F_FULLFSYNC` on Apple targets. M1.3 verifies this in the pinned toolchain's standard
  library source and records the file and line in a task note, and checks that `sync_all` on a
  directory succeeds on APFS.
- **Windows (M1.4):** `sync_data` and `sync_all` are expected to call `FlushFileBuffers`. Opening
  a directory needs `FILE_FLAG_BACKUP_SEMANTICS` (`0x0200_0000`), which `custom_flags` passes
  without `unsafe`. M1.4 verifies three things: that `FlushFileBuffers` on that directory handle
  succeeds, which Windows call `std::fs::rename` makes in the pinned toolchain, and that a renamed
  `CURRENT` file survives a power cut in a virtual machine. Every file is opened with
  `OpenOptionsExt::share_mode` allowing read, write, and delete sharing, so an SST file can be
  removed while a reader still holds it, as on Unix. `seek_read` moves the handle's file pointer
  as a side effect; the engine never uses the file pointer, so this is harmless.

## `MemVfs` and `FaultVfs`

M1.1 built `MemVfs`, in the module `mem`, and M1.5 built `FaultVfs`, in the module `fault`.

- `MemVfs` keeps files in memory with the same semantics as `OsVfs` and no durability model:
  everything is durable at once. `TxnDb::open_in_memory()` and `Database::open_in_memory()` use
  it, and so do most unit tests. A removed or replaced file stays readable and writable through
  the handles that have it open, as on Unix, and a lock belongs to the file, so it moves with a
  rename. It differs from the OS only where the engine never goes: it refuses a path with a `..`
  component (`InvalidInput`), renames files but not directories (`Unsupported`), gives the error
  Linux gives where the OSes disagree (`IsADirectory`, `NotADirectory`), and refuses a directory
  where a file is needed, or a file where a directory is needed, even where the OS would allow it.
- `FaultVfs` wraps another `Vfs`. Every operation goes to the wrapped one, which holds the files
  as a running process sees them, and `FaultVfs` keeps beside it a copy of each file, how many of
  its bytes are synced, and which names are durable. It is compiled for tests, and outside them
  only with the `fault-injection` feature, for `cargo xtask crash`, the fuzz targets, and other
  crates' tests. docs.rs builds with the feature, so the API reference shows it.

Built in M1.5 as sketched here, except that `crash` returns a `Result`: it rewrites the wrapped
`Vfs`, which can fail on a real disk. M3.3 added `hold_sync`, for the storage engine's
group-commit tests.

```rust
pub struct FaultVfs { /* the wrapped Vfs, a copy of each file, durable names, a schedule */ }

impl FaultVfs {
    pub fn new(inner: impl Vfs, profile: DirProfile) -> Self;
    pub fn crash(&self, tear: Tear) -> Result<(), VfsError>; // drop or tear unsynced writes
    pub fn fail_at(&self, op: OpKind, nth: u64, kind: io::ErrorKind);
    pub fn op_count(&self) -> u64;                           // operations so far, for crash points
    pub fn hold_sync(&self, nth: u64) -> SyncHold;           // M3.3: hold a sync until released
}

impl SyncHold {
    pub fn wait_reached(&self, timeout: Duration) -> bool;    // has the held sync started?
    pub fn release(self);                                    // let it go on; dropping does too
}

pub enum DirProfile { Unix, Ntfs }
pub enum Tear { DropAll, KeepAlignedPrefix { align: u32 } }
impl Tear { pub const SECTOR: u32 = 512; }
```

- `crash` throws away every write that wasn't synced, then rewrites the wrapped `Vfs` to what
  survives. With `Tear::KeepAlignedPrefix`, the way a torn sector write looks, every unsynced
  write but the last is kept whole, and the last ends at the largest multiple of `align`, counted
  from the start of the file, that isn't past its end. If that multiple is before the write
  starts, the last write is dropped whole. `Tear::SECTOR`, 512 bytes, is the usual `align`.
- The `Unix` profile keeps a create, rename, or remove pending until `sync_dir`. The `Ntfs`
  profile makes them durable at once, matching NTFS's metadata journal. Crash tests run both.
- `fail_at` makes the `nth` call of one kind of operation fail with the given error, so tests
  can check ADR-0011's rule that a failed sync halts writes.
- `op_count` lets `cargo xtask crash --exhaustive` crash once at each operation in turn.
- `hold_sync` makes the `nth` `sync_data` wait until the test releases it, so a test can hold a
  sync open while other threads commit, and count how many syncs serve them.

The code settles what the sketch leaves open:

- A crash ends the simulated process: every handle opened before it fails from then on with
  `Other`, and every lock taken before it is released, as the OS releases a dead process's locks.
  What survives counts as synced, so a second crash keeps it.
- If a rename between two directories is durable in only one of them, because a sync failed, the
  file survives a `Unix` crash under both names, as two files.
- `nth` counts from 1, the next call of that kind after `fail_at`, and each failure fires once.
  A failed operation never reaches the wrapped `Vfs` and changes nothing: a failed sync makes
  nothing durable. A later sync that succeeds still makes those bytes durable, so `FaultVfs`
  doesn't model an OS that discards what a failed sync was writing; ADR-0011's halt is what keeps
  the engine from relying on a retry.
- `rename_durable` is one `RenameDurable` operation, then one `SyncDir` operation for each
  directory it syncs: the target's, then the source's if that is another one, as `OsVfs` syncs
  them. A failure scheduled for one of those syncs leaves the file renamed but not durably, and
  names the directory, as `OsVfs`'s error does.
- `op_count` counts every operation, including the failed ones, and each `SyncDir` inside a
  rename. A crash's rewrite counts none.
- A directory is durable as soon as it is created, because the durability contract in
  `docs/03-platforms.md` covers files. A file already in the wrapped `Vfs` when `FaultVfs` first
  touches it is durable, with its contents then.
- `FaultVfs` holds one lock from the start of each operation to its end, so operations and
  crashes happen one at a time. Only `read_exact_at` releases it before reading, so many threads
  still read at once, and a held sync releases it while it waits, so other operations go on.
- `hold_sync`'s `nth` counts `sync_data` calls on any file, from 1, the next one. A held sync is
  counted in `op_count` when it is made, and once released it goes on as any other sync: it fails
  if `fail_at` scheduled it, or if a crash came while it waited.

## OS-seeded randomness

M1.2 built this on Linux, in the module `entropy`, as this section describes; M1.3 brings it to
macOS, and M1.4 to Windows. Until then, the module is compiled on Linux only.

```rust
pub struct OsEntropy { /* per-OS source */ }
impl softshell_core::id::Entropy for OsEntropy { /* fill(&mut self, buf) */ }
```

- **Linux and macOS:** each `fill` opens `/dev/urandom` with `std::fs::File` and reads exactly the
  bytes it asks for, so an `OsEntropy` holds no open file. An empty request reads nothing. If the
  file can't be opened or ends early, `fill` returns an `EntropyError` whose source names the file
  and keeps the OS's error.
- **Windows:** no device file exists, and the standard library has no stable public API for OS
  randomness. `OsEntropy` draws on `std::collections::hash_map::RandomState`, whose SipHash keys
  the standard library seeds from the OS, and hashes a counter and the time with them.
- `OsEntropy` supplies the random part of `Id`s and the database's `IDENTITY`, which need to be
  unpredictable enough not to collide, not secret. Its documentation says it must never generate
  a key, token, or other secret.

## Invariants

1. Every `Vfs` implementation passes the same conformance suite: create, append, read at offsets
   from many threads, rename over an existing file, remove a file another handle has open, sorted
   listing, and a second `lock_exclusive` failing with `Locked`.
2. After `FaultVfs::crash`, every byte synced before the crash reads back, and no byte written
   after the last sync does, except a torn prefix when `Tear` asks for one.
3. Under the `Unix` profile, a create, rename, or remove made since the last `sync_dir` is undone
   by a crash; under `Ntfs` it survives.
4. An operation that `fail_at` schedules returns that error, and the operations before it
   succeed.
5. A second process can't lock a database's `LOCK` file while the first holds it, on every
   supported OS.
6. `OsEntropy` returns different bytes on two calls, on every supported OS.
7. The crate contains no `unsafe` code.

## Tests

| Invariant | Test | Task |
| :- | :- | :- |
| 1 | `crates/platform/tests/conformance.rs`, run over `MemVfs` (M1.1), `OsVfs` in a temporary directory under `target/` (M1.2–M1.4), and `FaultVfs` without crashes, over `MemVfs` and, on Linux, over `OsVfs`, with the `fault-injection` feature (M1.5). `conformance_suite!(module, setup)` runs every case over one implementation, as one test each | M1.1–M1.5 |
| 2 | `fault::tests::crash_drops_exactly_the_unsynced_writes`, `crash_keeps_an_aligned_torn_prefix` | M1.5 |
| 3 | `fault::tests::directory_operations_follow_the_profile` | M1.5 |
| 4 | `fault::tests::scheduled_failures_fire_on_the_nth_call` | M1.5 |
| 5 | `crates/platform/tests/lock_across_processes.rs`, which starts its own test binary again as the child process with `std::process::Command` | M1.2–M1.4 |
| 6 | `entropy::tests::two_draws_differ`, a quick check rather than a randomness test | M1.2, M1.4 |
| 7 | `cargo xtask unsafe`, and the `forbid` lint at compile time | M0.6 |

- CI (M0.8) runs the conformance suite on every runner, so each OS's `OsVfs` is tested on that OS.
- The suite checks only what every supported OS does the same way. `mem::tests` checks the rest of
  `MemVfs`'s behavior, and `mem::tests::random_steps_match_a_model` runs random creates, appends,
  removes, renames, and reads against a map of file names to contents, with
  `softshell_core::testing::check_sized`. `crates/platform/tests/os_vfs.rs` checks the rest of
  `OsVfs`: reads past the largest file offset, a rename between directories, the error when the
  directory sync after a rename fails, and a lock that leaves the lock file's contents alone.
- `fault::tests` checks the rest of `FaultVfs`: a failure of each kind of operation, stale
  handles and released locks after a crash, files that were in the wrapped `Vfs` first, a rename
  durable in only one directory, `op_count`, held syncs, and a sync through a second handle.
  `fault::tests::random_steps_match_a_model` runs
  random creates, appends, syncs, removes, renames, and crashes, under both profiles and with both
  kinds of `Tear`, against a model of what each name and file should hold after each step.
- What a test can't observe, such as whether a sync reached the drive's stable storage, M1.3 and
  M1.4 check by reading the standard library's source for the pinned toolchain and by
  power-cutting a virtual machine; each task records how in its notes.
