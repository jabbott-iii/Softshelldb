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

//! The conformance suite: the cases every `Vfs` implementation must pass,
//! so that each operation means the same thing whichever one the engine
//! runs on (invariant 1 in `docs/subsystems/platform.md`).
//!
//! Each case is a function that takes a `&dyn Vfs` and an empty directory
//! that exists. `conformance_suite!(module, setup)` runs every case over
//! one implementation, as one test each, named `module::case`. `setup`
//! takes the case's name and returns the `Vfs` and the directory, so an
//! implementation over the real filesystem can give each case a directory
//! of its own.
//!
//! The cases check only what every supported OS does the same way. What
//! the OSes disagree on, such as the error for removing a directory, is
//! tested by each implementation's own tests.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;

use softshell_platform::error::{VfsError, VfsErrorKind};
#[cfg(feature = "fault-injection")]
use softshell_platform::fault::{DirProfile, FaultVfs};
use softshell_platform::mem::MemVfs;
#[cfg(target_os = "linux")]
use softshell_platform::os::OsVfs;
use softshell_platform::vfs::{OpKind, RandomAccessFile, Vfs};

/// Runs every case over the implementation that `$setup` makes.
macro_rules! conformance_suite {
    ($module:ident, $setup:ident) => {
        mod $module {
            conformance_suite!(
                @cases $setup;
                create_new_makes_an_empty_file,
                create_new_refuses_an_existing_file,
                create_new_needs_the_directory,
                appended_bytes_read_back_at_every_offset,
                open_append_continues_at_the_end,
                open_append_needs_an_existing_file,
                open_read_needs_an_existing_file,
                reads_from_many_threads_at_once,
                rename_replaces_the_target,
                rename_needs_the_source,
                remove_deletes_the_file,
                remove_keeps_open_readers_working,
                remove_needs_an_existing_file,
                list_dir_is_sorted_and_one_level_deep,
                list_dir_needs_an_existing_directory,
                create_dir_all_makes_every_missing_level,
                file_size_counts_every_appended_byte,
                sync_dir_needs_an_existing_directory,
                a_second_lock_fails_with_locked,
                lock_exclusive_creates_the_lock_file,
            );
        }
    };
    (@cases $setup:ident; $($case:ident),* $(,)?) => {
        $(
            #[test]
            fn $case() {
                let (vfs, root) = super::$setup(stringify!($case));
                super::$case(&vfs, &root);
            }
        )*
    };
}

conformance_suite!(mem_vfs, mem_vfs_setup);

/// A fresh `MemVfs` with the directory `db` in it. Every case has a
/// filesystem of its own, so the name isn't needed.
fn mem_vfs_setup(_case: &str) -> (MemVfs, PathBuf) {
    let vfs = MemVfs::new();
    let root = PathBuf::from("db");
    vfs.create_dir_all(&root)
        .expect("create the root directory");
    (vfs, root)
}

#[cfg(target_os = "linux")]
conformance_suite!(os_vfs, os_vfs_setup);

/// The real filesystem, with a fresh, empty directory for `case` under
/// `target/tmp`. That directory survives between runs, so whatever an
/// earlier run left in it is removed first.
#[cfg(target_os = "linux")]
fn os_vfs_setup(case: &str) -> (OsVfs, PathBuf) {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("conformance")
        .join(case);
    if root.exists() {
        std::fs::remove_dir_all(&root).expect("remove the old test directory");
    }
    std::fs::create_dir_all(&root).expect("create the test directory");
    (OsVfs::new(), root)
}

// `FaultVfs` without crashes passes every case over whichever `Vfs` it
// wraps. Its profile changes only what a crash keeps, so each run uses one.
#[cfg(feature = "fault-injection")]
conformance_suite!(fault_over_mem_vfs, fault_over_mem_vfs_setup);

#[cfg(feature = "fault-injection")]
fn fault_over_mem_vfs_setup(case: &str) -> (FaultVfs, PathBuf) {
    let (inner, root) = mem_vfs_setup(case);
    (FaultVfs::new(inner, DirProfile::Unix), root)
}

#[cfg(all(feature = "fault-injection", target_os = "linux"))]
conformance_suite!(fault_over_os_vfs, fault_over_os_vfs_setup);

/// The real filesystem under `target/tmp/conformance/fault/<case>`, so the
/// directories don't collide with those of the `os_vfs` run.
#[cfg(all(feature = "fault-injection", target_os = "linux"))]
fn fault_over_os_vfs_setup(case: &str) -> (FaultVfs, PathBuf) {
    let (inner, root) = os_vfs_setup(&format!("fault/{case}"));
    (FaultVfs::new(inner, DirProfile::Ntfs), root)
}

const NOT_FOUND: VfsErrorKind = VfsErrorKind::Io(io::ErrorKind::NotFound);

/// Checks that `result` failed with `kind`, naming `op` and `path`.
#[track_caller]
fn assert_fails<T>(result: Result<T, VfsError>, op: OpKind, path: &Path, kind: VfsErrorKind) {
    match result {
        Ok(_) => panic!("{op:?} on {} succeeded, expected {kind:?}", path.display()),
        Err(err) => assert_eq!(
            (err.op(), err.path(), err.target(), err.kind()),
            (op, path, None, kind)
        ),
    }
}

/// Creates `path` holding `bytes`, synced.
fn write(vfs: &dyn Vfs, path: &Path, bytes: &[u8]) {
    let mut file = vfs.create_new(path).expect("create the file");
    file.append(bytes).expect("append to the file");
    file.sync_data().expect("sync the file");
}

/// Every byte of `file`, read in one call.
fn read_all(file: &dyn RandomAccessFile) -> Vec<u8> {
    let mut buf = vec![0; usize::try_from(file.len()).expect("a small file")];
    file.read_exact_at(0, &mut buf)
        .expect("read the whole file");
    buf
}

/// The names in `dir`.
fn listed(vfs: &dyn Vfs, dir: &Path) -> Vec<OsString> {
    vfs.list_dir(dir).expect("list the directory")
}

fn names(names: &[&str]) -> Vec<OsString> {
    names.iter().map(OsString::from).collect()
}

fn create_new_makes_an_empty_file(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("a");
    let file = vfs.create_new(&path).expect("create the file");
    assert_eq!(file.len(), 0);
    assert!(file.is_empty());
    assert_eq!(vfs.file_size(&path).expect("the file's size"), 0);
    assert_eq!(listed(vfs, root), names(&["a"]));
    let reader = vfs.open_read(&path).expect("open the file for reading");
    assert_eq!(reader.len(), 0);
    assert!(reader.is_empty());
}

fn create_new_refuses_an_existing_file(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("a");
    write(vfs, &path, b"keep");
    let exists = VfsErrorKind::Io(io::ErrorKind::AlreadyExists);
    assert_fails(vfs.create_new(&path), OpKind::CreateNew, &path, exists);
    let reader = vfs.open_read(&path).expect("open the file for reading");
    assert_eq!(read_all(&*reader), b"keep");
}

fn create_new_needs_the_directory(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("missing").join("a");
    assert_fails(vfs.create_new(&path), OpKind::CreateNew, &path, NOT_FOUND);
    assert_eq!(listed(vfs, root), names(&[]));
}

fn appended_bytes_read_back_at_every_offset(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("a");
    let mut file = vfs.create_new(&path).expect("create the file");
    for part in [&b"hello"[..], b", ", b"", b"world!"] {
        file.append(part).expect("append to the file");
    }
    file.sync_data().expect("sync the file");
    let contents = b"hello, world!";
    assert_eq!(file.len(), 13);
    assert!(!file.is_empty());

    let reader = vfs.open_read(&path).expect("open the file for reading");
    assert_eq!(reader.len(), 13);
    for start in 0..=contents.len() {
        for end in start..=contents.len() {
            let mut buf = vec![0; end - start];
            let offset = u64::try_from(start).expect("a small offset");
            reader
                .read_exact_at(offset, &mut buf)
                .expect("read inside the file");
            assert_eq!(buf, contents[start..end], "bytes {start}..{end}");
        }
    }

    let eof = VfsErrorKind::Io(io::ErrorKind::UnexpectedEof);
    assert_fails(
        reader.read_exact_at(12, &mut [0; 2]),
        OpKind::ReadExactAt,
        &path,
        eof,
    );
    assert_fails(
        reader.read_exact_at(13, &mut [0; 1]),
        OpKind::ReadExactAt,
        &path,
        eof,
    );
    assert_fails(
        reader.read_exact_at(100, &mut [0; 1]),
        OpKind::ReadExactAt,
        &path,
        eof,
    );
    reader
        .read_exact_at(100, &mut [])
        .expect("an empty read succeeds anywhere");
}

fn open_append_continues_at_the_end(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("a");
    write(vfs, &path, b"abc");
    let mut file = vfs.open_append(&path).expect("open the file for appending");
    assert_eq!(file.len(), 3);
    file.append(b"def").expect("append to the file");
    file.sync_data().expect("sync the file");
    assert_eq!(file.len(), 6);
    let reader = vfs.open_read(&path).expect("open the file for reading");
    assert_eq!(read_all(&*reader), b"abcdef");
}

fn open_append_needs_an_existing_file(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("a");
    assert_fails(vfs.open_append(&path), OpKind::OpenAppend, &path, NOT_FOUND);
    assert_eq!(listed(vfs, root), names(&[]));
}

fn open_read_needs_an_existing_file(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("a");
    assert_fails(vfs.open_read(&path), OpKind::OpenRead, &path, NOT_FOUND);
}

/// The byte at `offset` in the file that `reads_from_many_threads_at_once`
/// writes. 251 is prime, so the pattern doesn't line up with any power of
/// two.
fn pattern(offset: usize) -> u8 {
    u8::try_from(offset % 251).expect("below 251")
}

fn reads_from_many_threads_at_once(vfs: &dyn Vfs, root: &Path) {
    const SIZE: usize = 64 * 1024;
    const THREADS: usize = 8;
    const READS: usize = 256;
    let path = root.join("a");
    let contents: Vec<u8> = (0..SIZE).map(pattern).collect();
    write(vfs, &path, &contents);
    let reader = vfs.open_read(&path).expect("open the file for reading");

    // Every thread starts reading at the same moment, through one handle.
    let start = Barrier::new(THREADS);
    thread::scope(|scope| {
        for t in 0..THREADS {
            let reader = Arc::clone(&reader);
            let start = &start;
            scope.spawn(move || {
                start.wait();
                for k in 0..READS {
                    let len = 1 + (t * 31 + k * 17) % 257;
                    let offset = (t * 7919 + k * 4099) % (SIZE - len);
                    let mut buf = vec![0; len];
                    let at = u64::try_from(offset).expect("a small offset");
                    reader
                        .read_exact_at(at, &mut buf)
                        .expect("read inside the file");
                    let want: Vec<u8> = (offset..offset + len).map(pattern).collect();
                    assert_eq!(buf, want, "thread {t}, read {k}: {len} bytes at {offset}");
                }
            });
        }
    });
}

fn rename_replaces_the_target(vfs: &dyn Vfs, root: &Path) {
    let from = root.join("CURRENT.tmp");
    let to = root.join("CURRENT");
    write(vfs, &to, b"old");
    write(vfs, &from, b"new contents");
    vfs.rename_durable(&from, &to)
        .expect("rename over the target");
    let reader = vfs.open_read(&to).expect("open the target for reading");
    assert_eq!(read_all(&*reader), b"new contents");
    assert_eq!(vfs.file_size(&to).expect("the target's size"), 12);
    assert_fails(vfs.open_read(&from), OpKind::OpenRead, &from, NOT_FOUND);
    assert_eq!(listed(vfs, root), names(&["CURRENT"]));

    let next = root.join("IDENTITY");
    vfs.rename_durable(&to, &next)
        .expect("rename to a new name");
    assert_eq!(listed(vfs, root), names(&["IDENTITY"]));
}

fn rename_needs_the_source(vfs: &dyn Vfs, root: &Path) {
    let from = root.join("a");
    let to = root.join("b");
    write(vfs, &to, b"keep");
    match vfs.rename_durable(&from, &to) {
        Ok(()) => panic!("renaming a missing file succeeded"),
        Err(err) => assert_eq!(
            (err.op(), err.path(), err.target(), err.kind()),
            (OpKind::RenameDurable, &*from, Some(&*to), NOT_FOUND)
        ),
    }
    let reader = vfs.open_read(&to).expect("open the target for reading");
    assert_eq!(read_all(&*reader), b"keep");
}

fn remove_deletes_the_file(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("a");
    let kept = root.join("b");
    write(vfs, &path, b"gone");
    write(vfs, &kept, b"kept");
    vfs.remove(&path).expect("remove the file");
    vfs.sync_dir(root).expect("sync the directory");
    assert_eq!(listed(vfs, root), names(&["b"]));
    assert_fails(vfs.open_read(&path), OpKind::OpenRead, &path, NOT_FOUND);
    assert_fails(vfs.file_size(&path), OpKind::FileSize, &path, NOT_FOUND);
    vfs.create_new(&path)
        .expect("create a file at the freed name");
}

fn remove_keeps_open_readers_working(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("000012.sst");
    write(vfs, &path, b"an installed table");
    let reader = vfs.open_read(&path).expect("open the file for reading");
    vfs.remove(&path).expect("remove a file a reader has open");
    assert_eq!(listed(vfs, root), names(&[]));
    assert_eq!(reader.len(), 18);
    assert_eq!(read_all(&*reader), b"an installed table");
    let mut buf = [0; 5];
    reader
        .read_exact_at(13, &mut buf)
        .expect("read the removed file");
    assert_eq!(&buf, b"table");
}

fn remove_needs_an_existing_file(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("a");
    assert_fails(vfs.remove(&path), OpKind::Remove, &path, NOT_FOUND);
}

fn list_dir_is_sorted_and_one_level_deep(vfs: &dyn Vfs, root: &Path) {
    for name in ["b", "a10", "a2", "Z", "000010.sst", "000009.wal"] {
        write(vfs, &root.join(name), b"");
    }
    vfs.create_dir_all(&root.join("tmp"))
        .expect("create a subdirectory");
    write(vfs, &root.join("tmp").join("000011.sst"), b"");
    assert_eq!(
        listed(vfs, root),
        names(&["000009.wal", "000010.sst", "Z", "a10", "a2", "b", "tmp"])
    );
    assert_eq!(listed(vfs, &root.join("tmp")), names(&["000011.sst"]));
}

fn list_dir_needs_an_existing_directory(vfs: &dyn Vfs, root: &Path) {
    let dir = root.join("missing");
    assert_fails(vfs.list_dir(&dir), OpKind::ListDir, &dir, NOT_FOUND);
}

fn create_dir_all_makes_every_missing_level(vfs: &dyn Vfs, root: &Path) {
    let deep = root.join("a").join("b").join("c");
    vfs.create_dir_all(&deep).expect("create the directories");
    vfs.create_dir_all(&deep)
        .expect("create them again, which changes nothing");
    vfs.create_dir_all(root)
        .expect("create an existing directory");
    assert_eq!(listed(vfs, root), names(&["a"]));
    assert_eq!(listed(vfs, &root.join("a")), names(&["b"]));
    assert_eq!(listed(vfs, &root.join("a").join("b")), names(&["c"]));
    assert_eq!(listed(vfs, &deep), names(&[]));
    write(vfs, &deep.join("f"), b"x");
    vfs.sync_dir(&deep).expect("sync the new directory");

    let file = root.join("f");
    write(vfs, &file, b"x");
    let exists = VfsErrorKind::Io(io::ErrorKind::AlreadyExists);
    assert_fails(
        vfs.create_dir_all(&file),
        OpKind::CreateDirAll,
        &file,
        exists,
    );
}

fn file_size_counts_every_appended_byte(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("a");
    let mut file = vfs.create_new(&path).expect("create the file");
    assert_eq!(vfs.file_size(&path).expect("the file's size"), 0);
    file.append(&[7; 1000]).expect("append to the file");
    assert_eq!(vfs.file_size(&path).expect("the size before a sync"), 1000);
    file.append(&[8; 24]).expect("append to the file");
    file.sync_data().expect("sync the file");
    assert_eq!(vfs.file_size(&path).expect("the size after a sync"), 1024);
    let missing = root.join("missing");
    assert_fails(
        vfs.file_size(&missing),
        OpKind::FileSize,
        &missing,
        NOT_FOUND,
    );
}

fn sync_dir_needs_an_existing_directory(vfs: &dyn Vfs, root: &Path) {
    vfs.sync_dir(root).expect("sync an empty directory");
    write(vfs, &root.join("a"), b"x");
    vfs.sync_dir(root)
        .expect("sync a directory with a file in it");
    let dir = root.join("missing");
    assert_fails(vfs.sync_dir(&dir), OpKind::SyncDir, &dir, NOT_FOUND);
}

fn a_second_lock_fails_with_locked(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("LOCK");
    let lock = vfs.lock_exclusive(&path).expect("take the lock");
    assert_eq!(lock.path(), path);
    for _ in 0..2 {
        assert_fails(
            vfs.lock_exclusive(&path),
            OpKind::LockExclusive,
            &path,
            VfsErrorKind::Locked,
        );
    }
    let other = vfs
        .lock_exclusive(&root.join("OTHER"))
        .expect("lock another file");
    drop(lock);
    let again = vfs.lock_exclusive(&path).expect("take the released lock");
    drop((again, other));
}

fn lock_exclusive_creates_the_lock_file(vfs: &dyn Vfs, root: &Path) {
    let path = root.join("LOCK");
    let lock = vfs.lock_exclusive(&path).expect("take the lock");
    assert_eq!(listed(vfs, root), names(&["LOCK"]));
    assert_eq!(vfs.file_size(&path).expect("the lock file's size"), 0);
    drop(lock);
    assert_eq!(listed(vfs, root), names(&["LOCK"]));
    let missing = root.join("missing").join("LOCK");
    assert_fails(
        vfs.lock_exclusive(&missing),
        OpKind::LockExclusive,
        &missing,
        NOT_FOUND,
    );
}
