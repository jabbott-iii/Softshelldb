// Copyright 2026 Joseph Anthony Abbott III
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#![forbid(unsafe_code)]

//! `softshell-platform` is the only softshellDB crate that touches files and the operating system.
//! It defines the [`Vfs`](vfs::Vfs) trait (a virtual filesystem: the file operations the storage
//! engine needs, and no others), so the engine has one meaning per operation on every OS. It has
//! the trait; [`MemVfs`](mem::MemVfs), which keeps files in memory; `fault::FaultVfs`, which
//! simulates crashes and I/O errors for tests; and, on Linux, `os::OsVfs` over the real
//! filesystem and `entropy::OsEntropy`, OS-seeded randomness for IDs. Roadmap tasks M1.3 and M1.4
//! bring `OsVfs` and `OsEntropy` to macOS and Windows.
//!
//! It depends only on the standard library and `softshell-core`, and contains no `unsafe` code.
//! Applications aren't meant to use it directly: the `softshelldb` crate will build on it and
//! re-export what callers need. Its design is in [`docs/subsystems/platform.md`], and what each
//! operation means on each OS in [`docs/03-platforms.md`].
//!
//! [`docs/subsystems/platform.md`]: https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/platform.md
//! [`docs/03-platforms.md`]: https://github.com/jabbott-iii/softshellDB/blob/main/docs/03-platforms.md
//!
//! # The parts
//!
//! - The interface: [`vfs::Vfs`], with the handles it opens, [`vfs::WritableFile`] for appending
//!   and [`vfs::RandomAccessFile`] for reading at offsets, and [`vfs::FileLock`], an exclusive
//!   lock released on drop.
//! - Errors: [`error::VfsError`], which names the [`vfs::OpKind`] that failed and its path, and
//!   keeps the OS's error as its source, and [`error::VfsErrorKind`] to match on.
//! - In memory: [`mem::MemVfs`], with the same meaning for each operation as the OS and no
//!   durability model.
//! - On the real filesystem, on Linux only: `os::OsVfs`, where each operation is one or two
//!   standard-library calls, with the durability `docs/03-platforms.md` specifies.
//! - Randomness, on Linux only: `entropy::OsEntropy`, which reads `/dev/urandom` and implements
//!   `softshell_core::id::Entropy` for the random part of IDs. It is never for secrets.
//! - For crash tests, with the `fault-injection` feature only: `fault::FaultVfs`, which wraps
//!   another `Vfs`, keeps what each sync made durable, and on a simulated crash rewrites the
//!   files to what a power loss would leave. It also makes chosen calls fail. `DirProfile` and
//!   `Tear` choose what a crash keeps. No release build turns the feature on.
//!
//! The last three aren't linked, because they aren't compiled on every OS, or without the
//! feature, and a link to them would break the docs build there.
//!
//! # Example
//!
//! Writing a file, making it durable, and reading part of it back, then taking a lock:
//!
//! ```
//! use std::path::Path;
//!
//! use softshell_platform::error::VfsErrorKind;
//! use softshell_platform::mem::MemVfs;
//! use softshell_platform::vfs::Vfs;
//!
//! let vfs = MemVfs::new();
//! let dir = Path::new("db");
//! vfs.create_dir_all(dir)?;
//!
//! let path = dir.join("000001.wal");
//! let mut file = vfs.create_new(&path)?;
//! file.append(b"hello, world")?;
//! file.sync_data()?; // the bytes are durable
//! vfs.sync_dir(dir)?; // and so is the new file's name
//!
//! let reader = vfs.open_read(&path)?;
//! let mut buf = [0; 5];
//! reader.read_exact_at(7, &mut buf)?;
//! assert_eq!(&buf, b"world");
//!
//! // One handle at a time holds a lock, and a second attempt fails at once.
//! let lock = vfs.lock_exclusive(&dir.join("LOCK"))?;
//! let err = vfs.lock_exclusive(&dir.join("LOCK")).unwrap_err();
//! assert_eq!(err.kind(), VfsErrorKind::Locked);
//! drop(lock);
//! vfs.lock_exclusive(&dir.join("LOCK"))?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! # Using it safely
//!
//! - Appended bytes are durable only after [`WritableFile::sync_data`](vfs::WritableFile::sync_data),
//!   and a created or removed file only after [`Vfs::sync_dir`](vfs::Vfs::sync_dir) on its
//!   directory. [`Vfs::rename_durable`](vfs::Vfs::rename_durable) is durable when it returns.
//! - Never retry a failed sync. The OS may have dropped the data it was syncing, so a retry can
//!   succeed without it reaching the disk; halt writes instead (ADR-0011, a failed sync halts
//!   writes).
//! - [`RandomAccessFile::read_exact_at`](vfs::RandomAccessFile::read_exact_at) has no shared
//!   file position, so any number of threads may read through one handle at once.
//! - A [`vfs::FileLock`] is held until it is dropped, and it also excludes other handles in the
//!   same process.
//! - [`mem::MemVfs`] refuses a path with a `..` component, and it renames files only.
//! - `fault::FaultVfs` is a test tool: it keeps a copy of every file in memory, and it runs one
//!   operation at a time, except reads.

#[cfg(target_os = "linux")]
pub mod entropy;
pub mod error;
#[cfg(any(test, feature = "fault-injection"))]
pub mod fault;
pub mod mem;
#[cfg(target_os = "linux")]
pub mod os;
pub mod vfs;

// The README's examples are compiled as doc tests too.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;
