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

//! [`MemVfs`], a [`Vfs`] that keeps its files in memory, for tests and for
//! databases that never touch the disk.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};

use crate::error::VfsError;
use crate::vfs::{FileLock, OpKind, RandomAccessFile, Vfs, WritableFile};

/// A [`Vfs`] that keeps its directories and files in memory.
///
/// It gives each operation the meaning the OS gives it, with no durability
/// model: everything is durable at once, so the syncs do nothing. A file
/// stays readable and writable through the handles that have it open after
/// it is removed or renamed over, as on Unix, and a lock belongs to the
/// file, so it moves with the file when the file is renamed.
///
/// It starts with no files. A root, such as `/` or the empty path that
/// relative paths start from, always exists as a directory. It differs from
/// the OS in a few places the engine never reaches:
///
/// - It doesn't resolve `..`: a path with a `..` component fails with
///   [`InvalidInput`](io::ErrorKind::InvalidInput). A `.` component is
///   ignored.
/// - It renames files only: renaming a directory fails with
///   [`Unsupported`](io::ErrorKind::Unsupported).
/// - Where the OSes disagree, it gives the error Linux gives, such as
///   [`IsADirectory`](io::ErrorKind::IsADirectory) for removing a directory
///   or opening one as a file, and
///   [`NotADirectory`](io::ErrorKind::NotADirectory) for a path that runs
///   through a file.
/// - It reports a directory where a file is needed, and a file where a
///   directory is needed, even where the OS would let the operation
///   through, such as the size of a directory or a sync of a file.
///
/// ```
/// use std::path::Path;
///
/// use softshell_platform::mem::MemVfs;
/// use softshell_platform::vfs::Vfs;
///
/// let vfs = MemVfs::new();
/// vfs.create_dir_all(Path::new("db"))?;
/// let mut file = vfs.create_new(Path::new("db/000001.sst"))?;
/// file.append(b"block")?;
/// assert_eq!(vfs.list_dir(Path::new("db"))?, ["000001.sst"]);
/// assert_eq!(vfs.file_size(Path::new("db/000001.sst"))?, 5);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Default)]
pub struct MemVfs {
    /// Every directory and file, by its path with `.` components removed.
    /// A path's descendants sort right after it, because `Path` compares
    /// one component at a time.
    tree: Mutex<BTreeMap<PathBuf, Node>>,
}

type Tree = BTreeMap<PathBuf, Node>;

enum Node {
    Dir,
    File(Arc<Inode>),
}

/// A root, which is always a directory.
static ROOT: Node = Node::Dir;

/// A file's contents and lock, shared by every handle that has it open, so
/// that it outlives its name.
#[derive(Default)]
struct Inode {
    data: RwLock<Vec<u8>>,
    locked: AtomicBool,
}

impl Inode {
    fn data(&self) -> RwLockReadGuard<'_, Vec<u8>> {
        // No code panics while holding this lock, so it is never poisoned.
        self.data.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn append(&self, bytes: &[u8]) {
        let mut data = self.data.write().unwrap_or_else(PoisonError::into_inner);
        data.extend_from_slice(bytes);
    }

    fn len(&self) -> u64 {
        to_u64(self.data().len())
    }
}

/// A `usize` as a `u64`, which every supported target holds exactly
/// (ADR-0006, 64-bit targets only).
fn to_u64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

impl MemVfs {
    /// An empty filesystem: only the roots exist.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn tree(&self) -> MutexGuard<'_, Tree> {
        // No code panics while holding this lock, so it is never poisoned.
        self.tree.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The file at `path`, which must exist.
    fn file(&self, path: &Path) -> io::Result<Arc<Inode>> {
        let key = normalize(path)?;
        let tree = self.tree();
        match node(&tree, &key) {
            Some(Node::File(inode)) => Ok(Arc::clone(inode)),
            Some(Node::Dir) => Err(io::ErrorKind::IsADirectory.into()),
            None => Err(missing(&tree, &key)),
        }
    }

    /// The directory at `dir`, which must exist, as the tree stores it.
    fn dir(tree: &Tree, dir: &Path) -> io::Result<PathBuf> {
        let key = normalize(dir)?;
        match node(tree, &key) {
            Some(Node::Dir) => Ok(key),
            Some(Node::File(_)) => Err(io::ErrorKind::NotADirectory.into()),
            None => Err(missing(tree, &key)),
        }
    }

    fn create(&self, path: &Path) -> io::Result<Arc<Inode>> {
        let key = normalize(path)?;
        let mut tree = self.tree();
        if node(&tree, &key).is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        check_parent(&tree, &key)?;
        let inode = Arc::new(Inode::default());
        tree.insert(key, Node::File(Arc::clone(&inode)));
        Ok(inode)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let key = normalize(path)?;
        let mut tree = self.tree();
        match node(&tree, &key) {
            Some(Node::File(_)) => {
                tree.remove(&key);
                Ok(())
            }
            Some(Node::Dir) => Err(io::ErrorKind::IsADirectory.into()),
            None => Err(missing(&tree, &key)),
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let from = normalize(from)?;
        let to = normalize(to)?;
        let mut tree = self.tree();
        match node(&tree, &from) {
            Some(Node::File(_)) => {}
            Some(Node::Dir) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the source is a directory, which MemVfs doesn't rename",
                ));
            }
            None => return Err(missing(&tree, &from)),
        }
        match node(&tree, &to) {
            Some(Node::Dir) => return Err(io::ErrorKind::IsADirectory.into()),
            Some(Node::File(_)) | None => {}
        }
        check_parent(&tree, &to)?;
        if from != to
            && let Some(file) = tree.remove(&from)
        {
            tree.insert(to, file);
        }
        Ok(())
    }

    fn make_dirs(&self, dir: &Path) -> io::Result<()> {
        let key = normalize(dir)?;
        let mut tree = self.tree();
        let levels: Vec<&Path> = key.ancestors().collect();
        for level in levels.into_iter().rev() {
            match node(&tree, level) {
                Some(Node::Dir) => {}
                Some(Node::File(_)) if level == key => {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                Some(Node::File(_)) => return Err(io::ErrorKind::NotADirectory.into()),
                None => {
                    tree.insert(level.to_path_buf(), Node::Dir);
                }
            }
        }
        Ok(())
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<OsString>> {
        let tree = self.tree();
        let dir = Self::dir(&tree, dir)?;
        // The directory's descendants follow it in the tree, and its
        // children among them come in name order.
        let after = (Bound::Excluded(dir.as_path()), Bound::Unbounded);
        Ok(tree
            .range::<Path, _>(after)
            .map(|(path, _)| path)
            .take_while(|path| path.starts_with(&dir))
            .filter(|path| path.parent() == Some(&dir))
            .filter_map(|path| path.file_name().map(OsStr::to_os_string))
            .collect())
    }

    /// The file at `path`, created empty if nothing is there.
    fn file_or_new(&self, path: &Path) -> io::Result<Arc<Inode>> {
        let key = normalize(path)?;
        let mut tree = self.tree();
        match node(&tree, &key) {
            Some(Node::File(inode)) => return Ok(Arc::clone(inode)),
            Some(Node::Dir) => return Err(io::ErrorKind::IsADirectory.into()),
            None => {}
        }
        check_parent(&tree, &key)?;
        let inode = Arc::new(Inode::default());
        tree.insert(key, Node::File(Arc::clone(&inode)));
        Ok(inode)
    }
}

/// `path` as the tree stores it: `.` components dropped, and `..` refused,
/// because resolving it needs the directory it names to exist.
fn normalize(path: &Path) -> io::Result<PathBuf> {
    let mut key = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the path has a `..` component, which MemVfs doesn't resolve",
                ));
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => key.push(component),
        }
    }
    Ok(key)
}

/// What is at `key`. A root has no parent and is always a directory.
fn node<'t>(tree: &'t Tree, key: &Path) -> Option<&'t Node> {
    if key.parent().is_none() {
        Some(&ROOT)
    } else {
        tree.get(key)
    }
}

/// The error for a `key` with nothing at it: `NotADirectory` if a file is
/// above it, as Linux and macOS say, and `NotFound` otherwise.
fn missing(tree: &Tree, key: &Path) -> io::Error {
    let under_a_file = key
        .ancestors()
        .skip(1)
        .any(|above| matches!(tree.get(above), Some(Node::File(_))));
    if under_a_file {
        io::ErrorKind::NotADirectory.into()
    } else {
        io::ErrorKind::NotFound.into()
    }
}

/// Checks that the directory a new entry at `key` goes in exists.
fn check_parent(tree: &Tree, key: &Path) -> io::Result<()> {
    match key.parent().and_then(|parent| node(tree, parent)) {
        Some(Node::Dir) => Ok(()),
        Some(Node::File(_)) | None => Err(missing(tree, key)),
    }
}

impl Vfs for MemVfs {
    fn create_new(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        let inode = self
            .create(path)
            .map_err(|error| VfsError::io(OpKind::CreateNew, path, error))?;
        Ok(Box::new(MemWritableFile { inode, len: 0 }))
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        let inode = self
            .file(path)
            .map_err(|error| VfsError::io(OpKind::OpenAppend, path, error))?;
        let len = inode.len();
        Ok(Box::new(MemWritableFile { inode, len }))
    }

    fn open_read(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>, VfsError> {
        let inode = self
            .file(path)
            .map_err(|error| VfsError::io(OpKind::OpenRead, path, error))?;
        let len = inode.len();
        Ok(Arc::new(MemRandomAccessFile {
            path: path.to_path_buf(),
            inode,
            len,
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), VfsError> {
        self.remove_file(path)
            .map_err(|error| VfsError::io(OpKind::Remove, path, error))
    }

    fn rename_durable(&self, from: &Path, to: &Path) -> Result<(), VfsError> {
        self.rename(from, to)
            .map_err(|error| VfsError::rename(from, to, error))
    }

    fn sync_dir(&self, dir: &Path) -> Result<(), VfsError> {
        // Everything is durable at once, so a sync only checks the path.
        Self::dir(&self.tree(), dir)
            .map(drop)
            .map_err(|error| VfsError::io(OpKind::SyncDir, dir, error))
    }

    fn create_dir_all(&self, dir: &Path) -> Result<(), VfsError> {
        self.make_dirs(dir)
            .map_err(|error| VfsError::io(OpKind::CreateDirAll, dir, error))
    }

    fn list_dir(&self, dir: &Path) -> Result<Vec<OsString>, VfsError> {
        self.list(dir)
            .map_err(|error| VfsError::io(OpKind::ListDir, dir, error))
    }

    fn file_size(&self, path: &Path) -> Result<u64, VfsError> {
        self.file(path)
            .map(|inode| inode.len())
            .map_err(|error| VfsError::io(OpKind::FileSize, path, error))
    }

    fn lock_exclusive(&self, path: &Path) -> Result<FileLock, VfsError> {
        let inode = self
            .file_or_new(path)
            .map_err(|error| VfsError::io(OpKind::LockExclusive, path, error))?;
        // The flag guards no other data: `compare_exchange` alone decides
        // which handle holds the lock. Acquire here and Release in
        // `MemLockGuard::drop` order the holders' work as a mutex would.
        if inode
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(VfsError::locked(path));
        }
        Ok(FileLock::new(path, MemLockGuard(inode)))
    }
}

impl fmt::Debug for MemVfs {
    /// Shows no paths or contents, which may be large or hold user data.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemVfs").finish_non_exhaustive()
    }
}

/// Holds a [`MemVfs`] file's lock until dropped.
struct MemLockGuard(Arc<Inode>);

impl Drop for MemLockGuard {
    fn drop(&mut self) {
        self.0.locked.store(false, Ordering::Release);
    }
}

struct MemWritableFile {
    inode: Arc<Inode>,
    /// The file's size at open, plus what this handle appended.
    len: u64,
}

impl WritableFile for MemWritableFile {
    fn append(&mut self, bytes: &[u8]) -> Result<(), VfsError> {
        self.inode.append(bytes);
        self.len = self.len.saturating_add(to_u64(bytes.len()));
        Ok(())
    }

    fn sync_data(&mut self) -> Result<(), VfsError> {
        // Everything is durable at once.
        Ok(())
    }

    fn len(&self) -> u64 {
        self.len
    }
}

struct MemRandomAccessFile {
    /// The path the file was opened by, for errors.
    path: PathBuf,
    inode: Arc<Inode>,
    /// The file's size at open.
    len: u64,
}

impl RandomAccessFile for MemRandomAccessFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VfsError> {
        if buf.is_empty() {
            return Ok(());
        }
        let data = self.inode.data();
        let source = usize::try_from(offset)
            .ok()
            .and_then(|start| Some(start..start.checked_add(buf.len())?))
            .and_then(|range| data.get(range));
        match source {
            Some(source) => {
                buf.copy_from_slice(source);
                Ok(())
            }
            None => Err(VfsError::io(
                OpKind::ReadExactAt,
                &self.path,
                io::ErrorKind::UnexpectedEof.into(),
            )),
        }
    }

    fn len(&self) -> u64 {
        self.len
    }
}

#[cfg(test)]
mod tests {
    use softshell_core::rng::Pcg32;
    use softshell_core::testing::check_sized;

    use super::*;
    use crate::error::VfsErrorKind;

    const NOT_FOUND: VfsErrorKind = VfsErrorKind::Io(io::ErrorKind::NotFound);

    /// A `MemVfs` with the directory `db` in it.
    fn vfs_with_db() -> MemVfs {
        let vfs = MemVfs::new();
        vfs.create_dir_all(Path::new("db")).unwrap();
        vfs
    }

    /// The error of `result`, which must have failed.
    #[track_caller]
    fn error<T>(result: Result<T, VfsError>) -> VfsError {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(error) => error,
        }
    }

    #[track_caller]
    fn assert_fails<T>(result: Result<T, VfsError>, op: OpKind, path: &str, kind: io::ErrorKind) {
        let error = error(result);
        assert_eq!(
            (error.op(), error.path(), error.kind()),
            (op, Path::new(path), VfsErrorKind::Io(kind))
        );
    }

    fn write(vfs: &MemVfs, path: &str, bytes: &[u8]) {
        vfs.create_new(Path::new(path))
            .expect("create the file")
            .append(bytes)
            .expect("append to the file");
    }

    fn read_all(file: &dyn RandomAccessFile) -> Vec<u8> {
        let mut buf = vec![0; usize::try_from(file.len()).expect("a small file")];
        file.read_exact_at(0, &mut buf).expect("read the file");
        buf
    }

    #[test]
    fn dot_components_name_the_same_entry() {
        let vfs = vfs_with_db();
        write(&vfs, "./db/./a", b"x");
        assert_eq!(read_all(&*vfs.open_read(Path::new("db/a")).unwrap()), b"x");
        assert_eq!(vfs.list_dir(Path::new("./db/")).unwrap(), ["a"]);
        assert_eq!(vfs.list_dir(Path::new(".")).unwrap(), ["db"]);
    }

    #[test]
    fn parent_components_are_refused() {
        let vfs = vfs_with_db();
        let kind = io::ErrorKind::InvalidInput;
        assert_fails(
            vfs.create_new(Path::new("db/../a")),
            OpKind::CreateNew,
            "db/../a",
            kind,
        );
        assert_fails(
            vfs.list_dir(Path::new("db/..")),
            OpKind::ListDir,
            "db/..",
            kind,
        );
        assert_fails(
            vfs.create_dir_all(Path::new("../up")),
            OpKind::CreateDirAll,
            "../up",
            kind,
        );
        let err = error(vfs.rename_durable(Path::new("db/a"), Path::new("db/../b")));
        assert_eq!(err.kind(), VfsErrorKind::Io(kind));
        assert_eq!(err.target(), Some(Path::new("db/../b")));
        assert_eq!(vfs.list_dir(Path::new("")).unwrap(), ["db"]);
    }

    #[test]
    fn roots_always_exist_and_absolute_paths_work() {
        let vfs = MemVfs::new();
        assert_eq!(vfs.list_dir(Path::new("")).unwrap(), Vec::<OsString>::new());
        assert_eq!(
            vfs.list_dir(Path::new("/")).unwrap(),
            Vec::<OsString>::new()
        );
        vfs.sync_dir(Path::new("/")).unwrap();
        vfs.create_dir_all(Path::new("/")).unwrap();
        vfs.create_dir_all(Path::new("/data/db")).unwrap();
        write(&vfs, "/data/db/a", b"abs");
        write(&vfs, "rel", b"rel");
        assert_eq!(vfs.list_dir(Path::new("/")).unwrap(), ["data"]);
        assert_eq!(vfs.list_dir(Path::new("")).unwrap(), ["rel"]);
        assert_eq!(vfs.file_size(Path::new("/data/db/a")).unwrap(), 3);
        assert_fails(
            vfs.create_new(Path::new("/")),
            OpKind::CreateNew,
            "/",
            io::ErrorKind::AlreadyExists,
        );
    }

    #[test]
    fn a_directory_is_refused_where_a_file_is_needed() {
        let vfs = vfs_with_db();
        vfs.create_dir_all(Path::new("db/sub")).unwrap();
        let is_dir = io::ErrorKind::IsADirectory;
        assert_fails(
            vfs.open_append(Path::new("db/sub")),
            OpKind::OpenAppend,
            "db/sub",
            is_dir,
        );
        assert_fails(
            vfs.open_read(Path::new("db/sub")),
            OpKind::OpenRead,
            "db/sub",
            is_dir,
        );
        assert_fails(
            vfs.remove(Path::new("db/sub")),
            OpKind::Remove,
            "db/sub",
            is_dir,
        );
        assert_fails(
            vfs.file_size(Path::new("db/sub")),
            OpKind::FileSize,
            "db/sub",
            is_dir,
        );
        assert_fails(
            vfs.lock_exclusive(Path::new("db/sub")),
            OpKind::LockExclusive,
            "db/sub",
            is_dir,
        );
        assert_fails(
            vfs.create_new(Path::new("db/sub")),
            OpKind::CreateNew,
            "db/sub",
            io::ErrorKind::AlreadyExists,
        );
        write(&vfs, "db/f", b"f");
        let err = error(vfs.rename_durable(Path::new("db/f"), Path::new("db/sub")));
        assert_eq!(err.kind(), VfsErrorKind::Io(is_dir));
        let err = error(vfs.rename_durable(Path::new("db/sub"), Path::new("db/moved")));
        assert_eq!(err.kind(), VfsErrorKind::Io(io::ErrorKind::Unsupported));
        assert_eq!(vfs.list_dir(Path::new("db")).unwrap(), ["f", "sub"]);
    }

    #[test]
    fn a_file_is_refused_where_a_directory_is_needed() {
        let vfs = vfs_with_db();
        write(&vfs, "db/f", b"f");
        let not_dir = io::ErrorKind::NotADirectory;
        assert_fails(
            vfs.sync_dir(Path::new("db/f")),
            OpKind::SyncDir,
            "db/f",
            not_dir,
        );
        assert_fails(
            vfs.list_dir(Path::new("db/f")),
            OpKind::ListDir,
            "db/f",
            not_dir,
        );
        assert_fails(
            vfs.create_dir_all(Path::new("db/f")),
            OpKind::CreateDirAll,
            "db/f",
            io::ErrorKind::AlreadyExists,
        );
        assert_fails(
            vfs.create_dir_all(Path::new("db/f/g/h")),
            OpKind::CreateDirAll,
            "db/f/g/h",
            not_dir,
        );
        assert_fails(
            vfs.create_new(Path::new("db/f/g")),
            OpKind::CreateNew,
            "db/f/g",
            not_dir,
        );
        assert_fails(
            vfs.open_read(Path::new("db/f/g")),
            OpKind::OpenRead,
            "db/f/g",
            not_dir,
        );
        assert_fails(
            vfs.lock_exclusive(Path::new("db/f/LOCK")),
            OpKind::LockExclusive,
            "db/f/LOCK",
            not_dir,
        );
        assert_eq!(vfs.list_dir(Path::new("db")).unwrap(), ["f"]);
    }

    #[test]
    fn a_reused_name_is_a_new_file_while_a_reader_keeps_the_old_one() {
        let vfs = vfs_with_db();
        write(&vfs, "db/a", b"old");
        let old = vfs.open_read(Path::new("db/a")).unwrap();
        vfs.remove(Path::new("db/a")).unwrap();
        write(&vfs, "db/a", b"newer");
        let new = vfs.open_read(Path::new("db/a")).unwrap();
        assert_eq!(read_all(&*old), b"old");
        assert_eq!(read_all(&*new), b"newer");
    }

    #[test]
    fn a_reader_of_a_replaced_file_keeps_the_old_contents() {
        let vfs = vfs_with_db();
        write(&vfs, "db/CURRENT", b"old");
        write(&vfs, "db/tmp", b"new");
        let old = vfs.open_read(Path::new("db/CURRENT")).unwrap();
        vfs.rename_durable(Path::new("db/tmp"), Path::new("db/CURRENT"))
            .unwrap();
        assert_eq!(read_all(&*old), b"old");
        let current = vfs.open_read(Path::new("db/CURRENT")).unwrap();
        assert_eq!(read_all(&*current), b"new");
    }

    #[test]
    fn a_writer_of_a_removed_file_keeps_working_without_bringing_it_back() {
        let vfs = vfs_with_db();
        let mut file = vfs.create_new(Path::new("db/a")).unwrap();
        file.append(b"ab").unwrap();
        vfs.remove(Path::new("db/a")).unwrap();
        file.append(b"cd").unwrap();
        file.sync_data().unwrap();
        assert_eq!(file.len(), 4);
        assert_fails(
            vfs.open_read(Path::new("db/a")),
            OpKind::OpenRead,
            "db/a",
            io::ErrorKind::NotFound,
        );
        assert_eq!(
            vfs.list_dir(Path::new("db")).unwrap(),
            Vec::<OsString>::new()
        );
    }

    #[test]
    fn a_lock_moves_with_its_file() {
        let vfs = vfs_with_db();
        let lock = vfs.lock_exclusive(Path::new("db/LOCK")).unwrap();
        vfs.rename_durable(Path::new("db/LOCK"), Path::new("db/LOCK2"))
            .unwrap();
        let err = error(vfs.lock_exclusive(Path::new("db/LOCK2")));
        assert_eq!(
            (err.op(), err.path(), err.kind()),
            (
                OpKind::LockExclusive,
                Path::new("db/LOCK2"),
                VfsErrorKind::Locked
            )
        );
        let other = vfs.lock_exclusive(Path::new("db/LOCK")).unwrap();
        drop(lock);
        let moved = vfs.lock_exclusive(Path::new("db/LOCK2")).unwrap();
        assert_eq!(moved.path(), Path::new("db/LOCK2"));
        assert_eq!(other.path(), Path::new("db/LOCK"));
    }

    #[test]
    fn renaming_a_file_to_itself_changes_nothing() {
        let vfs = vfs_with_db();
        write(&vfs, "db/a", b"same");
        vfs.rename_durable(Path::new("db/a"), Path::new("./db/a"))
            .unwrap();
        assert_eq!(
            read_all(&*vfs.open_read(Path::new("db/a")).unwrap()),
            b"same"
        );
        assert_eq!(vfs.list_dir(Path::new("db")).unwrap(), ["a"]);
    }

    #[test]
    fn a_rename_into_a_missing_directory_moves_nothing() {
        let vfs = vfs_with_db();
        write(&vfs, "db/a", b"a");
        let err = error(vfs.rename_durable(Path::new("db/a"), Path::new("db/none/a")));
        assert_eq!(err.kind(), NOT_FOUND);
        assert_eq!(vfs.list_dir(Path::new("db")).unwrap(), ["a"]);
    }

    #[test]
    fn a_writable_len_counts_only_its_own_appends() {
        let vfs = vfs_with_db();
        write(&vfs, "db/a", b"abc");
        let mut first = vfs.open_append(Path::new("db/a")).unwrap();
        let second = vfs.open_append(Path::new("db/a")).unwrap();
        first.append(b"de").unwrap();
        assert_eq!((first.len(), second.len()), (5, 3));
        assert_eq!(vfs.file_size(Path::new("db/a")).unwrap(), 5);
    }

    #[test]
    fn a_reader_len_is_the_size_at_open_but_later_bytes_read_back() {
        let vfs = vfs_with_db();
        let mut file = vfs.create_new(Path::new("db/a")).unwrap();
        file.append(b"abc").unwrap();
        let reader = vfs.open_read(Path::new("db/a")).unwrap();
        file.append(b"def").unwrap();
        assert_eq!(reader.len(), 3);
        let mut buf = [0; 3];
        reader.read_exact_at(3, &mut buf).unwrap();
        assert_eq!(&buf, b"def");
    }

    #[test]
    fn reads_at_huge_offsets_end_early_instead_of_overflowing() {
        let vfs = vfs_with_db();
        write(&vfs, "db/a", b"abc");
        let reader = vfs.open_read(Path::new("db/a")).unwrap();
        let eof = io::ErrorKind::UnexpectedEof;
        assert_fails(
            reader.read_exact_at(u64::MAX, &mut [0; 1]),
            OpKind::ReadExactAt,
            "db/a",
            eof,
        );
        let last = u64::try_from(usize::MAX).unwrap();
        assert_fails(
            reader.read_exact_at(last, &mut [0; 2]),
            OpKind::ReadExactAt,
            "db/a",
            eof,
        );
        reader.read_exact_at(u64::MAX, &mut []).unwrap();
    }

    #[test]
    fn debug_shows_no_contents() {
        let vfs = vfs_with_db();
        write(&vfs, "db/secret", b"user data");
        assert_eq!(format!("{vfs:?}"), "MemVfs { .. }");
    }

    /// One step of the model test, over the files `db/0` to `db/3`.
    #[derive(Debug)]
    enum Step {
        Create(u8),
        Append(u8, Vec<u8>),
        Remove(u8),
        Rename(u8, u8),
        Read { file: u8, offset: u64, len: usize },
    }

    fn pick_file(rng: &mut Pcg32) -> u8 {
        u8::try_from(rng.range(0..4)).expect("below 4")
    }

    fn generate_steps(rng: &mut Pcg32, size: u32) -> Vec<Step> {
        let file = pick_file;
        (0..size)
            .map(|_| match rng.range(0..5) {
                0 => Step::Create(file(rng)),
                1 => {
                    let len = rng.range(0..9);
                    let bytes = (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect();
                    Step::Append(file(rng), bytes)
                }
                2 => Step::Remove(file(rng)),
                3 => Step::Rename(file(rng), file(rng)),
                _ => Step::Read {
                    file: file(rng),
                    offset: rng.range(0..24),
                    len: usize::try_from(rng.range(0..12)).expect("below 12"),
                },
            })
            .collect()
    }

    fn path(file: u8) -> PathBuf {
        Path::new("db").join(file.to_string())
    }

    /// Runs `steps` on a `MemVfs` and on a map of file names to contents,
    /// and checks that every result, listing, and size agrees.
    fn steps_match_the_model(steps: &[Step]) -> Result<(), String> {
        let vfs = vfs_with_db();
        let mut model: BTreeMap<u8, Vec<u8>> = BTreeMap::new();
        for (n, step) in steps.iter().enumerate() {
            let (got, want): (Result<Vec<u8>, VfsErrorKind>, Result<Vec<u8>, VfsErrorKind>) =
                match step {
                    Step::Create(f) => (
                        vfs.create_new(&path(*f))
                            .map(|_| vec![])
                            .map_err(|e| e.kind()),
                        if model.contains_key(f) {
                            Err(VfsErrorKind::Io(io::ErrorKind::AlreadyExists))
                        } else {
                            model.insert(*f, vec![]);
                            Ok(vec![])
                        },
                    ),
                    Step::Append(f, bytes) => (
                        vfs.open_append(&path(*f))
                            .and_then(|mut file| {
                                file.append(bytes)?;
                                Ok(file.len().to_le_bytes().to_vec())
                            })
                            .map_err(|e| e.kind()),
                        match model.get_mut(f) {
                            Some(data) => {
                                data.extend_from_slice(bytes);
                                Ok(to_u64(data.len()).to_le_bytes().to_vec())
                            }
                            None => Err(NOT_FOUND),
                        },
                    ),
                    Step::Remove(f) => (
                        vfs.remove(&path(*f)).map(|()| vec![]).map_err(|e| e.kind()),
                        model.remove(f).map(|_| vec![]).ok_or(NOT_FOUND),
                    ),
                    Step::Rename(from, to) => (
                        vfs.rename_durable(&path(*from), &path(*to))
                            .map(|()| vec![])
                            .map_err(|e| e.kind()),
                        match model.remove(from) {
                            Some(data) => {
                                model.insert(*to, data);
                                Ok(vec![])
                            }
                            None => Err(NOT_FOUND),
                        },
                    ),
                    Step::Read { file, offset, len } => (
                        vfs.open_read(&path(*file))
                            .and_then(|reader| {
                                let mut buf = vec![0; *len];
                                reader.read_exact_at(*offset, &mut buf)?;
                                Ok(buf)
                            })
                            .map_err(|e| e.kind()),
                        match model.get(file) {
                            None => Err(NOT_FOUND),
                            Some(_) if *len == 0 => Ok(vec![]),
                            Some(data) => usize::try_from(*offset)
                                .ok()
                                .and_then(|start| data.get(start..start.checked_add(*len)?))
                                .map(<[u8]>::to_vec)
                                .ok_or(VfsErrorKind::Io(io::ErrorKind::UnexpectedEof)),
                        },
                    ),
                };
            if got != want {
                return Err(format!("step {n}, {step:?}: got {got:?}, want {want:?}"));
            }
            let listed = vfs.list_dir(Path::new("db")).map_err(|e| e.to_string())?;
            let expected: Vec<OsString> = model.keys().map(|f| f.to_string().into()).collect();
            if listed != expected {
                return Err(format!(
                    "after step {n}: listed {listed:?}, want {expected:?}"
                ));
            }
            for (f, data) in &model {
                let size = vfs.file_size(&path(*f)).map_err(|e| e.to_string())?;
                if size != to_u64(data.len()) {
                    return Err(format!(
                        "after step {n}: file {f} has size {size}, want {}",
                        data.len()
                    ));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn random_steps_match_a_model() {
        check_sized("mem_vfs_matches_a_model", 200, generate_steps, |steps| {
            steps_match_the_model(steps)
        });
    }
}
