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

//! [`OsVfs`], the [`Vfs`] over the real filesystem, built from the standard
//! library's file calls alone.
//!
//! This module is compiled on Linux only. Roadmap task M1.3 adds macOS,
//! after it checks that the standard library's syncs reach the drive there,
//! and M1.4 adds Windows. "`OsVfs`: the real filesystem" in
//! `docs/subsystems/platform.md` names the call behind each operation, and
//! "The durability contract" in `docs/03-platforms.md` says what each one
//! guarantees on Linux.

use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::VfsError;
use crate::vfs::{FileLock, OpKind, RandomAccessFile, Vfs, WritableFile};

/// A [`Vfs`] over the real filesystem.
///
/// Each operation is one or two standard-library calls, so its meaning is
/// the OS's:
///
/// - [`WritableFile::append`] writes to a file opened for appending, and
///   [`WritableFile::sync_data`] is `fdatasync(2)`.
/// - [`RandomAccessFile::read_exact_at`] is `pread(2)`, which has no shared
///   file position.
/// - [`Vfs::sync_dir`] opens the directory and calls `fsync(2)` on it.
/// - [`Vfs::rename_durable`] is `rename(2)`, which replaces the target in
///   one atomic step, then a sync of the target's directory, and of the
///   source's too if it is another directory.
/// - [`Vfs::lock_exclusive`] is `flock(2)` with `LOCK_EX | LOCK_NB`. The
///   lock belongs to the open file, so it excludes other handles in this
///   process as well as other processes, and the OS releases it when the
///   process exits, however it exits.
///
/// Where the trait leaves something to the OS, such as the error for
/// removing a directory, `OsVfs` gives the OS's answer. It never changes a
/// path's case or Unicode form, and it resolves a relative path against the
/// process's working directory, as the OS does.
///
/// Available on Linux only: roadmap task M1.3 adds macOS and M1.4 adds
/// Windows.
///
/// ```no_run
/// use std::path::Path;
///
/// use softshell_platform::os::OsVfs;
/// use softshell_platform::vfs::Vfs;
///
/// let vfs = OsVfs::new();
/// let dir = Path::new("/var/lib/app/db");
/// vfs.create_dir_all(dir)?;
/// let _lock = vfs.lock_exclusive(&dir.join("LOCK"))?;
///
/// let mut file = vfs.create_new(&dir.join("CURRENT.tmp"))?;
/// file.append(b"MANIFEST-000001\n")?;
/// file.sync_data()?;
/// vfs.rename_durable(&dir.join("CURRENT.tmp"), &dir.join("CURRENT"))?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Default)]
pub struct OsVfs {
    /// Keeps the struct from being built with a literal outside this
    /// module, so fields can be added later without breaking callers.
    _private: (),
}

impl OsVfs {
    /// The real filesystem.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl fmt::Debug for OsVfs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OsVfs").finish_non_exhaustive()
    }
}

/// The directory that holds `path`, for syncing it. A relative path with
/// one component, such as `CURRENT`, is in the working directory, `.`. A
/// path with no parent, such as `/`, is returned as it is.
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => path,
    }
}

/// Opens `dir` and syncs it, so the names created, renamed, or removed in
/// it are durable.
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

impl Vfs for OsVfs {
    fn create_new(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(path)
            .map_err(|error| VfsError::io(OpKind::CreateNew, path, error))?;
        Ok(Box::new(OsWritableFile {
            file,
            path: path.to_path_buf(),
            len: 0,
        }))
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        let open = || {
            let file = OpenOptions::new().append(true).open(path)?;
            let len = file.metadata()?.len();
            Ok((file, len))
        };
        let (file, len) = open().map_err(|error| VfsError::io(OpKind::OpenAppend, path, error))?;
        Ok(Box::new(OsWritableFile {
            file,
            path: path.to_path_buf(),
            len,
        }))
    }

    fn open_read(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>, VfsError> {
        let open = || {
            let file = File::open(path)?;
            let len = file.metadata()?.len();
            Ok((file, len))
        };
        let (file, len) = open().map_err(|error| VfsError::io(OpKind::OpenRead, path, error))?;
        Ok(Arc::new(OsRandomAccessFile {
            file,
            path: path.to_path_buf(),
            len,
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), VfsError> {
        fs::remove_file(path).map_err(|error| VfsError::io(OpKind::Remove, path, error))
    }

    fn rename_durable(&self, from: &Path, to: &Path) -> Result<(), VfsError> {
        fs::rename(from, to).map_err(|error| VfsError::rename(from, to, error))?;
        // The rename has happened. If a sync fails now, the file has its new
        // name but may lose it in a crash, so the error is the sync's, naming
        // the directory, not the rename's.
        let to_dir = parent_dir(to);
        self.sync_dir(to_dir)?;
        let from_dir = parent_dir(from);
        if from_dir != to_dir {
            self.sync_dir(from_dir)?;
        }
        Ok(())
    }

    fn sync_dir(&self, dir: &Path) -> Result<(), VfsError> {
        sync_dir(dir).map_err(|error| VfsError::io(OpKind::SyncDir, dir, error))
    }

    fn create_dir_all(&self, dir: &Path) -> Result<(), VfsError> {
        fs::create_dir_all(dir).map_err(|error| VfsError::io(OpKind::CreateDirAll, dir, error))
    }

    fn list_dir(&self, dir: &Path) -> Result<Vec<OsString>, VfsError> {
        let list = || {
            let mut names = fs::read_dir(dir)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<io::Result<Vec<OsString>>>()?;
            names.sort_unstable();
            Ok(names)
        };
        list().map_err(|error| VfsError::io(OpKind::ListDir, dir, error))
    }

    fn file_size(&self, path: &Path) -> Result<u64, VfsError> {
        fs::metadata(path)
            .map(|metadata| metadata.len())
            .map_err(|error| VfsError::io(OpKind::FileSize, path, error))
    }

    fn lock_exclusive(&self, path: &Path) -> Result<FileLock, VfsError> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|error| VfsError::io(OpKind::LockExclusive, path, error))?;
        match file.try_lock() {
            // Closing the file, when the `FileLock` drops it, releases the
            // lock.
            Ok(()) => Ok(FileLock::new(path, file)),
            Err(TryLockError::WouldBlock) => Err(VfsError::locked(path)),
            Err(TryLockError::Error(error)) => {
                Err(VfsError::io(OpKind::LockExclusive, path, error))
            }
        }
    }
}

/// A file open for appending: the OS writes every byte at the end.
struct OsWritableFile {
    file: File,
    /// The path the file was opened by, for errors.
    path: PathBuf,
    /// The file's size at open, plus what this handle appended.
    len: u64,
}

impl WritableFile for OsWritableFile {
    fn append(&mut self, bytes: &[u8]) -> Result<(), VfsError> {
        self.file
            .write_all(bytes)
            .map_err(|error| VfsError::io(OpKind::Append, &self.path, error))?;
        // A slice is never longer than `isize::MAX` bytes, so this fits.
        let appended = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        self.len = self.len.saturating_add(appended);
        Ok(())
    }

    fn sync_data(&mut self) -> Result<(), VfsError> {
        self.file
            .sync_data()
            .map_err(|error| VfsError::io(OpKind::SyncData, &self.path, error))
    }

    fn len(&self) -> u64 {
        self.len
    }
}

/// A file open for reading at offsets.
struct OsRandomAccessFile {
    file: File,
    /// The path the file was opened by, for errors.
    path: PathBuf,
    /// The file's size at open.
    len: u64,
}

/// The largest offset a Linux file can reach: `loff_t`, the kernel's file
/// offset, is a signed 64-bit integer.
const MAX_OFFSET: u64 = i64::MAX.unsigned_abs();

impl RandomAccessFile for OsRandomAccessFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VfsError> {
        // `pread(2)` refuses a range that ends past `MAX_OFFSET` with
        // `EINVAL`. No file reaches that far, so the file has ended before
        // the buffer is full, and the error says so, as for any other read
        // past the end.
        let len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        let past_any_file = offset.checked_add(len).is_none_or(|end| end > MAX_OFFSET);
        if !buf.is_empty() && past_any_file {
            return Err(VfsError::io(
                OpKind::ReadExactAt,
                &self.path,
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the range ends past the largest offset a file can have",
                ),
            ));
        }
        FileExt::read_exact_at(&self.file, buf, offset)
            .map_err(|error| VfsError::io(OpKind::ReadExactAt, &self.path, error))
    }

    fn len(&self) -> u64 {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_largest_offset_is_i64_max() {
        assert_eq!(MAX_OFFSET, 9_223_372_036_854_775_807);
    }

    #[test]
    fn debug_shows_no_fields() {
        assert_eq!(format!("{:?}", OsVfs::new()), "OsVfs { .. }");
    }
}
