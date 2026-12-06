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

//! The file interface the storage engine uses: the [`Vfs`] trait, the
//! [`WritableFile`] and [`RandomAccessFile`] handles it opens, the
//! [`FileLock`] it takes, and [`OpKind`], which names each operation.
//!
//! Every implementation gives each operation the same meaning, the one
//! "The durability contract" in `docs/03-platforms.md` specifies, so the
//! engine reasons about one set of rules on every OS. The conformance suite
//! in `crates/platform/tests/conformance.rs` runs the same cases over each
//! implementation to check that it does.
//!
//! The durability rules:
//!
//! - Bytes appended to a file are durable only after
//!   [`WritableFile::sync_data`] returns `Ok`.
//! - A file created or removed in a directory is durable only after
//!   [`Vfs::sync_dir`] on that directory returns `Ok`.
//! - [`Vfs::rename_durable`] is durable when it returns `Ok`.
//! - A failed sync is never retried. After a sync error, the OS may have
//!   dropped the unwritten data, so a retry could report success for data
//!   that never reached the disk. The engine halts writes instead
//!   (ADR-0011, a commit is visible only after it is durable).

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::VfsError;

/// A virtual filesystem: the file operations the storage engine needs, and
/// no others.
///
/// An implementation takes each path as given, and never changes its case
/// or its Unicode form. Writable files are append-only, because the engine
/// never overwrites a byte it wrote (ADR-0007, an LSM tree whose files never
/// change once written). The trait is dyn-compatible, so the engine can hold
/// an `Arc<dyn Vfs>`.
///
/// # Errors
///
/// Each method fails with a [`VfsError`] that names the operation and the
/// path. Where the error comes from the OS, its kind is the OS error's
/// [`io::ErrorKind`](std::io::ErrorKind), and the OS error is its source.
/// Each method's section lists the kinds every implementation gives for the
/// same cause; the OS may report others, such as a full disk.
pub trait Vfs: Send + Sync + 'static {
    /// Creates a new, empty file at `path` and opens it for appending.
    ///
    /// The new file is durable only after [`sync_dir`](Vfs::sync_dir) on
    /// its directory.
    ///
    /// # Errors
    ///
    /// - [`AlreadyExists`](std::io::ErrorKind::AlreadyExists) if a file or
    ///   directory is already at `path`.
    /// - [`NotFound`](std::io::ErrorKind::NotFound) if `path`'s directory
    ///   doesn't exist.
    fn create_new(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError>;

    /// Opens the existing file at `path` for appending, after the bytes it
    /// already holds.
    ///
    /// # Errors
    ///
    /// - [`NotFound`](std::io::ErrorKind::NotFound) if no file is at `path`.
    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError>;

    /// Opens the existing file at `path` for reading at offsets.
    ///
    /// # Errors
    ///
    /// - [`NotFound`](std::io::ErrorKind::NotFound) if no file is at `path`.
    fn open_read(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>, VfsError>;

    /// Removes the file at `path`. A handle that has the file open keeps
    /// reading or writing it.
    ///
    /// The removal is durable only after [`sync_dir`](Vfs::sync_dir) on the
    /// file's directory.
    ///
    /// # Errors
    ///
    /// - [`NotFound`](std::io::ErrorKind::NotFound) if no file is at `path`.
    fn remove(&self, path: &Path) -> Result<(), VfsError>;

    /// Renames the file at `from` to `to`, replacing any file at `to` in
    /// one atomic step, then syncs the directory, so the rename is durable
    /// when this returns `Ok`.
    ///
    /// # Errors
    ///
    /// - [`NotFound`](std::io::ErrorKind::NotFound) if no file is at
    ///   `from`, or `to`'s directory doesn't exist.
    ///
    /// These name [`OpKind::RenameDurable`], `from`, and `to`. If the rename
    /// itself succeeded and the directory sync after it failed, the error is
    /// the sync's instead: [`OpKind::SyncDir`] and the directory. The file
    /// then has its new name, but the rename may not survive a crash.
    fn rename_durable(&self, from: &Path, to: &Path) -> Result<(), VfsError>;

    /// Makes durable every file created, renamed, or removed in `dir` so
    /// far.
    ///
    /// # Errors
    ///
    /// - [`NotFound`](std::io::ErrorKind::NotFound) if `dir` doesn't exist.
    fn sync_dir(&self, dir: &Path) -> Result<(), VfsError>;

    /// Creates the directory `dir` and each missing directory above it. A
    /// directory that already exists is left as it is.
    ///
    /// # Errors
    ///
    /// - [`AlreadyExists`](std::io::ErrorKind::AlreadyExists) if a file is
    ///   at `dir`.
    fn create_dir_all(&self, dir: &Path) -> Result<(), VfsError>;

    /// The names of the files and directories directly in `dir`, sorted in
    /// [`OsString`] order.
    ///
    /// # Errors
    ///
    /// - [`NotFound`](std::io::ErrorKind::NotFound) if `dir` doesn't exist.
    fn list_dir(&self, dir: &Path) -> Result<Vec<OsString>, VfsError>;

    /// The size of the file at `path`, in bytes, counting bytes appended
    /// but not yet synced.
    ///
    /// # Errors
    ///
    /// - [`NotFound`](std::io::ErrorKind::NotFound) if no file is at `path`.
    fn file_size(&self, path: &Path) -> Result<u64, VfsError>;

    /// Takes an exclusive lock on the file at `path`, creating the file,
    /// empty, if it doesn't exist. The lock is held until the returned
    /// [`FileLock`] is dropped.
    ///
    /// It never waits: if any other handle holds the lock, in another
    /// process or in this one, it fails at once.
    ///
    /// # Errors
    ///
    /// - [`VfsErrorKind::Locked`](crate::error::VfsErrorKind::Locked) if
    ///   another handle holds the lock.
    /// - [`NotFound`](std::io::ErrorKind::NotFound) if `path`'s directory
    ///   doesn't exist.
    fn lock_exclusive(&self, path: &Path) -> Result<FileLock, VfsError>;
}

/// A file open for appending, from [`Vfs::create_new`] or
/// [`Vfs::open_append`].
pub trait WritableFile: Send {
    /// Writes `bytes` at the end of the file. They are durable only after
    /// [`sync_data`](WritableFile::sync_data).
    ///
    /// # Errors
    ///
    /// Whatever the OS reports, such as
    /// [`StorageFull`](std::io::ErrorKind::StorageFull).
    fn append(&mut self, bytes: &[u8]) -> Result<(), VfsError>;

    /// Makes the file's contents so far, and the size needed to read them,
    /// durable: every byte appended to the file, through this handle or any
    /// other, as the OS's sync acts on the file rather than the handle. So
    /// one thread may sync through a second handle while another appends
    /// through the first.
    ///
    /// # Errors
    ///
    /// Whatever the OS reports. Never retry a failed sync: the data it was
    /// syncing may be gone even if a retry succeeds (ADR-0011).
    fn sync_data(&mut self) -> Result<(), VfsError>;

    /// The file's size when this handle opened it, plus every byte this
    /// handle has appended since.
    fn len(&self) -> u64;

    /// Whether [`len`](WritableFile::len) is 0.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A file open for reading at offsets, from [`Vfs::open_read`].
///
/// It has no shared file position, so any number of threads may read
/// through one handle at once.
pub trait RandomAccessFile: Send + Sync {
    /// Fills `buf` with the bytes that start at `offset`. An empty `buf`
    /// succeeds at any offset.
    ///
    /// # Errors
    ///
    /// - [`UnexpectedEof`](std::io::ErrorKind::UnexpectedEof) if the file
    ///   ends before `buf` is full. What `buf` then holds is unspecified.
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VfsError>;

    /// The file's size when it was opened. Reads aren't limited to it: the
    /// engine opens files for reading only once it has finished writing
    /// them, so the two agree.
    fn len(&self) -> u64;

    /// Whether [`len`](RandomAccessFile::len) is 0.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// An exclusive lock on a file, from [`Vfs::lock_exclusive`]. Dropping it
/// releases the lock.
#[must_use = "the lock is released as soon as the `FileLock` is dropped"]
pub struct FileLock {
    path: PathBuf,
    /// What holds the lock: a guard of the implementation's own. Dropping it
    /// releases the lock.
    _held: Box<dyn Send + Sync>,
}

impl FileLock {
    /// A lock on `path`, held for as long as `held` lives.
    pub(crate) fn new(path: &Path, held: impl Send + Sync + 'static) -> Self {
        Self {
            path: path.to_path_buf(),
            _held: Box::new(held),
        }
    }

    /// The path of the locked file, as it was passed to
    /// [`Vfs::lock_exclusive`].
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl fmt::Debug for FileLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileLock")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// The directory that holds `path`, which [`Vfs::rename_durable`] syncs. A
/// relative path with one component, such as `CURRENT`, is in the working
/// directory, `.`. A path with no parent, such as `/`, is returned as it is.
///
/// Only `OsVfs` and `FaultVfs` use it, so it is compiled where they are.
#[cfg(any(target_os = "linux", test, feature = "fault-injection"))]
pub(crate) fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => path,
    }
}

/// One operation of [`Vfs`], [`WritableFile`], or [`RandomAccessFile`]: the
/// one a [`VfsError`] says failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OpKind {
    /// [`Vfs::create_new`].
    CreateNew,
    /// [`Vfs::open_append`].
    OpenAppend,
    /// [`Vfs::open_read`].
    OpenRead,
    /// [`Vfs::remove`].
    Remove,
    /// [`Vfs::rename_durable`].
    RenameDurable,
    /// [`Vfs::sync_dir`].
    SyncDir,
    /// [`Vfs::create_dir_all`].
    CreateDirAll,
    /// [`Vfs::list_dir`].
    ListDir,
    /// [`Vfs::file_size`].
    FileSize,
    /// [`Vfs::lock_exclusive`].
    LockExclusive,
    /// [`WritableFile::append`].
    Append,
    /// [`WritableFile::sync_data`].
    SyncData,
    /// [`RandomAccessFile::read_exact_at`].
    ReadExactAt,
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    /// Sets its flag when dropped.
    struct SetOnDrop(Arc<AtomicBool>);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn file_lock_keeps_its_guard_until_dropped() {
        let dropped = Arc::new(AtomicBool::new(false));
        let lock = FileLock::new(Path::new("db/LOCK"), SetOnDrop(Arc::clone(&dropped)));
        assert_eq!(lock.path(), Path::new("db/LOCK"));
        assert!(!dropped.load(Ordering::SeqCst));
        drop(lock);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn the_parent_of_a_bare_name_is_the_working_directory() {
        assert_eq!(parent_dir(Path::new("CURRENT")), Path::new("."));
    }

    #[test]
    fn the_parent_of_a_nested_path_is_its_directory() {
        assert_eq!(parent_dir(Path::new("db/CURRENT")), Path::new("db"));
        assert_eq!(
            parent_dir(Path::new("/var/db/CURRENT")),
            Path::new("/var/db")
        );
        assert_eq!(parent_dir(Path::new("/CURRENT")), Path::new("/"));
    }

    #[test]
    fn a_root_is_its_own_parent() {
        assert_eq!(parent_dir(Path::new("/")), Path::new("/"));
    }

    #[test]
    fn file_lock_debug_shows_the_path() {
        let lock = FileLock::new(Path::new("db/LOCK"), ());
        assert_eq!(format!("{lock:?}"), r#"FileLock { path: "db/LOCK", .. }"#);
    }
}
