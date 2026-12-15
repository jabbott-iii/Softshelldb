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

//! A `Vfs` over `MemVfs` that counts what the engine does to SST files:
//! the opens for reading, the reads, and the bytes written, and which files
//! still have a read handle open. `op_counts` and `caches` check the
//! engine's work through it.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use softshell_platform::error::VfsError;
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{FileLock, RandomAccessFile, Vfs, WritableFile};

/// What a [`CountingVfs`] has counted so far, of SST files only.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    /// Calls to `open_read`.
    pub(crate) opens: u64,
    /// Calls to `read_exact_at`, through any handle.
    pub(crate) reads: u64,
    /// Bytes appended, through any handle.
    pub(crate) written: u64,
}

/// The counts, shared by the `Vfs` and the handles it gives out.
///
/// Every count is read on the thread that made the operations it counts,
/// or after a lock, a join, or a wait on a condition variable that orders
/// those operations before the read, so `Relaxed` is strong enough.
#[derive(Default)]
struct Shared {
    opens: AtomicU64,
    reads: AtomicU64,
    written: AtomicU64,
    /// How many read handles are open on each SST file.
    handles: Mutex<BTreeMap<PathBuf, usize>>,
}

/// A `MemVfs` that counts what is done to SST files.
#[derive(Default)]
pub(crate) struct CountingVfs {
    inner: MemVfs,
    shared: Arc<Shared>,
}

/// Whether `path` names an SST file, in the database directory or in
/// `tmp/`.
fn is_table(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "sst")
}

impl CountingVfs {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// What has been counted so far.
    pub(crate) fn counts(&self) -> Counts {
        Counts {
            opens: self.shared.opens.load(Ordering::Relaxed),
            reads: self.shared.reads.load(Ordering::Relaxed),
            written: self.shared.written.load(Ordering::Relaxed),
        }
    }

    /// The SST files with a read handle open.
    pub(crate) fn open_tables(&self) -> BTreeSet<PathBuf> {
        let handles = self.shared.handles.lock().expect("no handle panics");
        handles.keys().cloned().collect()
    }

    /// The SST files in `dir`.
    pub(crate) fn tables(&self, dir: &Path) -> BTreeSet<PathBuf> {
        self.inner
            .list_dir(dir)
            .expect("the directory lists")
            .into_iter()
            .map(|name| dir.join(name))
            .filter(|path| is_table(path))
            .collect()
    }
}

/// A read handle on an SST file, which counts its reads and, while it is
/// open, the handles on its file.
struct CountedReader {
    inner: Arc<dyn RandomAccessFile>,
    path: PathBuf,
    shared: Arc<Shared>,
}

impl CountedReader {
    fn new(inner: Arc<dyn RandomAccessFile>, path: &Path, shared: &Arc<Shared>) -> Self {
        let mut handles = shared.handles.lock().expect("no handle panics");
        *handles.entry(path.to_path_buf()).or_insert(0) += 1;
        Self {
            inner,
            path: path.to_path_buf(),
            shared: Arc::clone(shared),
        }
    }
}

impl Drop for CountedReader {
    fn drop(&mut self) {
        let mut handles = self.shared.handles.lock().expect("no handle panics");
        if let Some(count) = handles.get_mut(&self.path) {
            *count -= 1;
            if *count == 0 {
                handles.remove(&self.path);
            }
        }
    }
}

impl RandomAccessFile for CountedReader {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VfsError> {
        self.shared.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.read_exact_at(offset, buf)
    }

    fn len(&self) -> u64 {
        self.inner.len()
    }
}

/// An SST file being written, which counts the bytes appended.
struct CountedWriter {
    inner: Box<dyn WritableFile>,
    shared: Arc<Shared>,
}

impl WritableFile for CountedWriter {
    fn append(&mut self, bytes: &[u8]) -> Result<(), VfsError> {
        self.inner.append(bytes)?;
        let len = u64::try_from(bytes.len()).expect("a length fits a u64");
        self.shared.written.fetch_add(len, Ordering::Relaxed);
        Ok(())
    }

    fn sync_data(&mut self) -> Result<(), VfsError> {
        self.inner.sync_data()
    }

    fn len(&self) -> u64 {
        self.inner.len()
    }
}

impl CountingVfs {
    /// `file`, counted if it is an SST file.
    fn writer(&self, path: &Path, file: Box<dyn WritableFile>) -> Box<dyn WritableFile> {
        if is_table(path) {
            Box::new(CountedWriter {
                inner: file,
                shared: Arc::clone(&self.shared),
            })
        } else {
            file
        }
    }
}

impl Vfs for CountingVfs {
    fn create_new(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        Ok(self.writer(path, self.inner.create_new(path)?))
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        Ok(self.writer(path, self.inner.open_append(path)?))
    }

    fn open_read(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>, VfsError> {
        let file = self.inner.open_read(path)?;
        if !is_table(path) {
            return Ok(file);
        }
        self.shared.opens.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(CountedReader::new(file, path, &self.shared)))
    }

    fn remove(&self, path: &Path) -> Result<(), VfsError> {
        self.inner.remove(path)
    }

    fn rename_durable(&self, from: &Path, to: &Path) -> Result<(), VfsError> {
        self.inner.rename_durable(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> Result<(), VfsError> {
        self.inner.sync_dir(dir)
    }

    fn create_dir_all(&self, dir: &Path) -> Result<(), VfsError> {
        self.inner.create_dir_all(dir)
    }

    fn list_dir(&self, dir: &Path) -> Result<Vec<OsString>, VfsError> {
        self.inner.list_dir(dir)
    }

    fn file_size(&self, path: &Path) -> Result<u64, VfsError> {
        self.inner.file_size(path)
    }

    fn lock_exclusive(&self, path: &Path) -> Result<FileLock, VfsError> {
        self.inner.lock_exclusive(path)
    }
}
