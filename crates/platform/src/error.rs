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

//! [`VfsError`], this crate's one error type: which operation failed, on
//! which path, and why.

use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use crate::vfs::OpKind;

/// An error from a [`Vfs`](crate::vfs::Vfs) operation or a file handle.
///
/// It names the operation and the path. When the OS reported the error, it
/// keeps the OS's [`io::Error`] as its [`source`](Error::source), so the OS
/// error code isn't lost. Its `Display` describes this layer only, as every
/// softshellDB error's does; print it with its causes to see why the
/// operation failed.
///
/// ```
/// use std::io;
/// use std::path::Path;
///
/// use softshell_platform::error::VfsErrorKind;
/// use softshell_platform::mem::MemVfs;
/// use softshell_platform::vfs::{OpKind, Vfs};
///
/// let vfs = MemVfs::new();
/// let err = vfs.file_size(Path::new("missing")).unwrap_err();
/// assert_eq!(err.op(), OpKind::FileSize);
/// assert_eq!(err.path(), Path::new("missing"));
/// assert_eq!(err.kind(), VfsErrorKind::Io(io::ErrorKind::NotFound));
/// assert_eq!(err.to_string(), "failed to read the size of missing");
/// ```
#[derive(Debug)]
pub struct VfsError {
    op: OpKind,
    path: PathBuf,
    target: Option<PathBuf>,
    cause: Cause,
}

/// Why the operation failed.
#[derive(Debug)]
enum Cause {
    Io(io::Error),
    Locked,
}

/// What kind of failure a [`VfsError`] is, for a caller to match on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VfsErrorKind {
    /// The OS reported an error of this kind. `MemVfs` reports the kind
    /// the OS would.
    Io(io::ErrorKind),
    /// [`Vfs::lock_exclusive`](crate::vfs::Vfs::lock_exclusive) found the
    /// lock held by another handle, in another process or in this one. The
    /// database reports this as its Locked error.
    Locked,
}

impl VfsError {
    /// `op` on `path` failed with `error`.
    pub(crate) fn io(op: OpKind, path: &Path, error: io::Error) -> Self {
        Self {
            op,
            path: path.to_path_buf(),
            target: None,
            cause: Cause::Io(error),
        }
    }

    /// Renaming `from` to `to` failed with `error`.
    pub(crate) fn rename(from: &Path, to: &Path, error: io::Error) -> Self {
        Self {
            op: OpKind::RenameDurable,
            path: from.to_path_buf(),
            target: Some(to.to_path_buf()),
            cause: Cause::Io(error),
        }
    }

    /// Another handle holds the lock on `path`.
    pub(crate) fn locked(path: &Path) -> Self {
        Self {
            op: OpKind::LockExclusive,
            path: path.to_path_buf(),
            target: None,
            cause: Cause::Locked,
        }
    }

    /// The operation that failed.
    #[must_use]
    pub const fn op(&self) -> OpKind {
        self.op
    }

    /// The path the operation was given: for a rename, the file being
    /// renamed.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// For a rename, the path the file was being renamed to; for any other
    /// operation, `None`.
    #[must_use]
    pub fn target(&self) -> Option<&Path> {
        self.target.as_deref()
    }

    /// What kind of failure this is.
    #[must_use]
    pub fn kind(&self) -> VfsErrorKind {
        match &self.cause {
            Cause::Io(error) => VfsErrorKind::Io(error.kind()),
            Cause::Locked => VfsErrorKind::Locked,
        }
    }
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = self.path.display();
        match self.op {
            OpKind::CreateNew => write!(f, "failed to create {path}"),
            OpKind::OpenAppend => write!(f, "failed to open {path} for appending"),
            OpKind::OpenRead => write!(f, "failed to open {path} for reading"),
            OpKind::Remove => write!(f, "failed to remove {path}"),
            OpKind::RenameDurable => match &self.target {
                Some(target) => write!(f, "failed to rename {path} to {}", target.display()),
                None => write!(f, "failed to rename {path}"),
            },
            OpKind::SyncDir => write!(f, "failed to sync the directory {path}"),
            OpKind::CreateDirAll => write!(f, "failed to create the directory {path}"),
            OpKind::ListDir => write!(f, "failed to list the directory {path}"),
            OpKind::FileSize => write!(f, "failed to read the size of {path}"),
            OpKind::LockExclusive => write!(f, "failed to lock {path}"),
            OpKind::Append => write!(f, "failed to append to {path}"),
            OpKind::SyncData => write!(f, "failed to sync {path}"),
            OpKind::ReadExactAt => write!(f, "failed to read {path}"),
        }?;
        // A held lock has no OS error behind it, so the reason goes here.
        match self.cause {
            Cause::Io(_) => Ok(()),
            Cause::Locked => f.write_str(": it is already locked"),
        }
    }
}

impl Error for VfsError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match &self.cause {
            Cause::Io(error) => Some(error),
            Cause::Locked => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn not_found(op: OpKind) -> VfsError {
        VfsError::io(op, Path::new("db/x"), io::ErrorKind::NotFound.into())
    }

    #[test]
    fn display_is_pinned_for_every_operation() {
        let ops = [
            OpKind::CreateNew,
            OpKind::OpenAppend,
            OpKind::OpenRead,
            OpKind::Remove,
            OpKind::RenameDurable,
            OpKind::SyncDir,
            OpKind::CreateDirAll,
            OpKind::ListDir,
            OpKind::FileSize,
            OpKind::LockExclusive,
            OpKind::Append,
            OpKind::SyncData,
            OpKind::ReadExactAt,
        ];
        let shown: Vec<String> = ops.map(|op| not_found(op).to_string()).into();
        assert_eq!(
            shown,
            [
                "failed to create db/x",
                "failed to open db/x for appending",
                "failed to open db/x for reading",
                "failed to remove db/x",
                "failed to rename db/x",
                "failed to sync the directory db/x",
                "failed to create the directory db/x",
                "failed to list the directory db/x",
                "failed to read the size of db/x",
                "failed to lock db/x",
                "failed to append to db/x",
                "failed to sync db/x",
                "failed to read db/x",
            ]
        );
    }

    #[test]
    fn an_io_error_keeps_the_os_error_as_its_source() {
        let os_error = io::Error::new(io::ErrorKind::StorageFull, "no space left on device");
        let err = VfsError::io(OpKind::Append, Path::new("db/000009.wal"), os_error);
        assert_eq!(err.op(), OpKind::Append);
        assert_eq!(err.path(), Path::new("db/000009.wal"));
        assert_eq!(err.target(), None);
        assert_eq!(err.kind(), VfsErrorKind::Io(io::ErrorKind::StorageFull));
        assert_eq!(err.to_string(), "failed to append to db/000009.wal");
        let source = err.source().map(ToString::to_string);
        assert_eq!(source.as_deref(), Some("no space left on device"));
    }

    #[test]
    fn a_rename_error_names_both_paths() {
        let err = VfsError::rename(
            Path::new("db/tmp/CURRENT"),
            Path::new("db/CURRENT"),
            io::ErrorKind::NotFound.into(),
        );
        assert_eq!(err.op(), OpKind::RenameDurable);
        assert_eq!(err.path(), Path::new("db/tmp/CURRENT"));
        assert_eq!(err.target(), Some(Path::new("db/CURRENT")));
        assert_eq!(err.kind(), VfsErrorKind::Io(io::ErrorKind::NotFound));
        assert_eq!(
            err.to_string(),
            "failed to rename db/tmp/CURRENT to db/CURRENT"
        );
        assert!(err.source().is_some());
    }

    #[test]
    fn a_held_lock_is_its_own_kind_with_no_source() {
        let err = VfsError::locked(Path::new("db/LOCK"));
        assert_eq!(err.op(), OpKind::LockExclusive);
        assert_eq!(err.path(), Path::new("db/LOCK"));
        assert_eq!(err.target(), None);
        assert_eq!(err.kind(), VfsErrorKind::Locked);
        assert_eq!(
            err.to_string(),
            "failed to lock db/LOCK: it is already locked"
        );
        assert!(err.source().is_none());
    }

    #[test]
    fn errors_cross_threads() {
        fn send_sync<T: Send + Sync + 'static>() {}
        send_sync::<VfsError>();
    }
}
