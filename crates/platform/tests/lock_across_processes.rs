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

//! A second process can't lock a `LOCK` file while the first holds it
//! (invariant 5 in `docs/subsystems/platform.md`), which is what stops two
//! processes from opening one database.
//!
//! The test starts this same test binary again as the child process, told
//! to run only `child_tries_the_lock`, with `CHILD_LOCK` naming the file to
//! lock. The child writes what it got into `child-result` beside the lock
//! file, and the parent reads it. A file, not the child's output, carries
//! the answer, because the test harness adds its own lines to the output.

#![cfg(target_os = "linux")]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use softshell_platform::os::OsVfs;
use softshell_platform::vfs::Vfs;

/// The variable that names the lock file, set only in the child process.
const CHILD_LOCK: &str = "SOFTSHELL_PLATFORM_TEST_CHILD_LOCK";

/// A fresh, empty directory for one test. `target/tmp` survives between
/// runs, so whatever an earlier run left is removed first.
fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("lock_across_processes")
        .join(name);
    if dir.exists() {
        fs::remove_dir_all(&dir).expect("remove the old test directory");
    }
    fs::create_dir_all(&dir).expect("create the test directory");
    dir
}

/// Runs `child_tries_the_lock` in a child process on `lock`, and returns
/// what it got: `acquired`, or the kind of error.
fn child_tries(lock: &Path) -> String {
    let result = lock.with_file_name("child-result");
    if result.exists() {
        fs::remove_file(&result).expect("remove the last child's result");
    }
    let exe = env::current_exe().expect("the test binary's path");
    let output = Command::new(exe)
        .args(["child_tries_the_lock", "--exact", "--test-threads=1"])
        .env(CHILD_LOCK, lock)
        .output()
        .expect("run the child process");
    assert!(
        output.status.success(),
        "the child process failed: {}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    fs::read_to_string(&result).expect("read the child's result, which it writes when it runs")
}

#[test]
fn a_child_process_cannot_lock_a_file_the_parent_holds() {
    let path = dir("parent_holds").join("LOCK");
    let vfs = OsVfs::new();
    let lock = vfs.lock_exclusive(&path).expect("take the lock");
    assert_eq!(child_tries(&path), "Locked");
    assert_eq!(child_tries(&path), "Locked");
    drop(lock);
    assert_eq!(child_tries(&path), "acquired");
    // The child's lock ended with the child, so this process can take it.
    let again = vfs.lock_exclusive(&path).expect("take the lock again");
    drop(again);
}

/// The child process's side of
/// `a_child_process_cannot_lock_a_file_the_parent_holds`. It has work to do
/// only in the child, where `CHILD_LOCK` is set; in the parent's own run it
/// returns at once.
#[test]
fn child_tries_the_lock() {
    let Some(lock) = env::var_os(CHILD_LOCK) else {
        return;
    };
    let lock = PathBuf::from(lock);
    let outcome = match OsVfs::new().lock_exclusive(&lock) {
        Ok(_held) => "acquired".to_owned(),
        Err(err) => format!("{:?}", err.kind()),
    };
    fs::write(lock.with_file_name("child-result"), outcome).expect("write the result");
}
