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

//! `OsVfs`'s behavior beyond the conformance suite, in real directories
//! under `target/tmp`: where the OS's own answer would break the `Vfs`
//! contract, and the errors only a real filesystem can produce.

#![cfg(target_os = "linux")]

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use softshell_platform::error::VfsErrorKind;
use softshell_platform::os::OsVfs;
use softshell_platform::vfs::{OpKind, Vfs};

/// A fresh, empty directory for one test. `target/tmp` survives between
/// runs, so whatever an earlier run left is removed first, after making
/// every directory in it writable again.
fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("os_vfs")
        .join(name);
    if dir.exists() {
        restore_permissions(&dir);
        fs::remove_dir_all(&dir).expect("remove the old test directory");
    }
    fs::create_dir_all(&dir).expect("create the test directory");
    dir
}

/// Gives `dir` and the directories in it back their usual permissions.
fn restore_permissions(dir: &Path) {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755))
        .expect("make the directory writable");
    for entry in fs::read_dir(dir).expect("list the directory") {
        let entry = entry.expect("read a directory entry");
        if entry.file_type().expect("the entry's type").is_dir() {
            restore_permissions(&entry.path());
        }
    }
}

/// Creates `path` holding `bytes`, synced.
fn write(vfs: &OsVfs, path: &Path, bytes: &[u8]) {
    let mut file = vfs.create_new(path).expect("create the file");
    file.append(bytes).expect("append to the file");
    file.sync_data().expect("sync the file");
}

#[test]
fn reads_past_the_largest_offset_fail_with_unexpected_eof() {
    let dir = dir("largest_offset");
    let path = dir.join("a");
    let vfs = OsVfs::new();
    write(&vfs, &path, b"abc");
    let reader = vfs.open_read(&path).expect("open the file for reading");
    let max = u64::try_from(i64::MAX).expect("i64::MAX is positive");
    // The first read ends exactly at the largest offset, which the OS
    // accepts and finds past the end; the others end beyond it, which the OS
    // refuses with `EINVAL`.
    for (offset, len) in [
        (max - 1, 1),
        (max, 1),
        (max - 1, 2),
        (max + 1, 1),
        (u64::MAX, 1),
    ] {
        let mut buf = vec![0; len];
        let err = reader
            .read_exact_at(offset, &mut buf)
            .expect_err("a read far past the end fails");
        assert_eq!(
            (err.op(), err.path(), err.kind()),
            (
                OpKind::ReadExactAt,
                &*path,
                VfsErrorKind::Io(io::ErrorKind::UnexpectedEof)
            ),
            "{len} bytes at {offset}"
        );
    }
    reader
        .read_exact_at(u64::MAX, &mut [])
        .expect("an empty read succeeds at any offset");
}

#[test]
fn rename_moves_a_file_between_directories() {
    let dir = dir("rename_between");
    let (tmp, db) = (dir.join("tmp"), dir.join("db"));
    let vfs = OsVfs::new();
    vfs.create_dir_all(&tmp).expect("create tmp");
    vfs.create_dir_all(&db).expect("create db");
    write(&vfs, &tmp.join("000007.sst"), b"table");
    vfs.rename_durable(&tmp.join("000007.sst"), &db.join("000007.sst"))
        .expect("rename into another directory");
    assert!(vfs.list_dir(&tmp).expect("list tmp").is_empty());
    assert_eq!(vfs.list_dir(&db).expect("list db"), ["000007.sst"]);
    assert_eq!(vfs.file_size(&db.join("000007.sst")).expect("the size"), 5);
}

#[test]
fn a_failed_directory_sync_after_a_rename_names_the_directory() {
    let dir = dir("rename_sync_fails");
    let (from, sealed) = (dir.join("CURRENT.tmp"), dir.join("sealed"));
    let to = sealed.join("CURRENT");
    let vfs = OsVfs::new();
    write(&vfs, &from, b"MANIFEST-000002\n");
    vfs.create_dir_all(&sealed).expect("create the directory");
    // Without read permission, a name can still be added to the directory,
    // but the directory can't be opened to sync it.
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o300))
        .expect("take away read permission");
    let privileged = fs::read_dir(&sealed).is_ok();
    let result = vfs.rename_durable(&from, &to);
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o755))
        .expect("give back read permission");

    if privileged {
        // A process that ignores permissions, such as root in a container,
        // opens the directory anyway, so the rename is durable.
        result.expect("rename and sync");
    } else {
        let err = result.expect_err("the directory can't be opened to sync it");
        assert_eq!(
            (err.op(), err.path(), err.target(), err.kind()),
            (
                OpKind::SyncDir,
                &*sealed,
                None,
                VfsErrorKind::Io(io::ErrorKind::PermissionDenied)
            )
        );
    }
    // Either way, the file has its new name.
    assert_eq!(
        vfs.list_dir(&sealed).expect("list the directory"),
        ["CURRENT"]
    );
    assert_eq!(vfs.list_dir(&dir).expect("list the root"), ["sealed"]);
}

#[test]
fn lock_exclusive_keeps_what_the_lock_file_holds() {
    let dir = dir("lock_keeps_contents");
    let path = dir.join("LOCK");
    let vfs = OsVfs::new();
    write(&vfs, &path, b"held by an earlier run");
    let lock = vfs.lock_exclusive(&path).expect("take the lock");
    assert_eq!(vfs.file_size(&path).expect("the lock file's size"), 22);
    drop(lock);
    assert_eq!(
        fs::read(&path).expect("read the lock file"),
        b"held by an earlier run"
    );
}
