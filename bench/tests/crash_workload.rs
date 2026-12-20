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

//! `crash-workload` run the way `cargo xtask crash` runs it: the built
//! binary over the real filesystem, killed while it commits, then run again
//! with `--verify` on the directory the kill left.
//!
//! The unit tests beside the binary check each verdict of `--verify` on
//! databases built over `MemVfs`; these check the process: real kills, the
//! acknowledgments read from a pipe, and the exit codes.
//!
//! `OsVfs` is built on Linux only until roadmap tasks M1.3 (macOS) and M1.4
//! (Windows), so the tests that kill a workload run on Linux only, and on
//! other targets these check that the workload says it needs `OsVfs`
//! (ADR-0022).

#[cfg(target_os = "linux")]
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

/// A new, empty directory of this test's own.
fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("crash-workload")
        .join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("the test's own directory can be removed");
    }
    std::fs::create_dir_all(&dir).expect("the test's own directory can be created");
    dir
}

fn workload() -> Command {
    Command::new(env!("CARGO_BIN_EXE_crash-workload"))
}

/// Starts the workload of `seed` in `dir`.
fn start(dir: &Path, seed: u64) -> Child {
    workload()
        .arg("--dir")
        .arg(dir)
        .args(["--seed", &seed.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the workload that cargo built for these tests starts")
}

/// Runs the workload of `seed` in `dir` until it has acknowledged `count`
/// commits, kills it, and returns every sequence number it acknowledged,
/// including any printed between the last one read and the kill.
#[cfg(target_os = "linux")]
fn kill_after(dir: &Path, seed: u64, count: usize) -> Vec<u64> {
    let mut child = start(dir, seed);
    let mut lines = BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
    let mut acks = Vec::new();
    while acks.len() < count {
        let line = lines
            .next()
            .expect("the workload acknowledges commits")
            .expect("the workload's output can be read");
        acks.push(parse_ack(&line));
    }
    child.kill().expect("the workload can be killed");
    let status = child.wait().expect("the killed workload can be waited for");
    assert!(!status.success(), "the workload ended on its own: {status}");
    acks.extend(lines.map(|line| parse_ack(&line.expect("the workload's output can be read"))));
    acks
}

#[cfg(target_os = "linux")]
fn parse_ack(line: &str) -> u64 {
    line.strip_prefix("ack ")
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("not an acknowledgment: {line:?}"))
}

fn verify(dir: &Path, seed: u64, acked: u64) -> Output {
    workload()
        .arg("--verify")
        .arg("--dir")
        .arg(dir)
        .args(["--seed", &seed.to_string()])
        .args(["--acked", &acked.to_string()])
        .output()
        .expect("the workload that cargo built for these tests starts")
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).expect("the workload prints UTF-8")
}

#[cfg(target_os = "linux")]
#[test]
fn a_database_killed_mid_run_verifies() {
    let dir = scratch("killed");
    let acks = kill_after(&dir, 1, 20);
    assert!(acks.windows(2).all(|pair| pair[0] < pair[1]), "{acks:?}");
    let last = *acks.last().unwrap();
    let output = verify(&dir, 1, last);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    let stdout = text(&output.stdout);
    assert!(
        stdout.starts_with("verified: recovered through sequence ")
            && stdout.contains(&format!(", acknowledged through {last}; ")),
        "{stdout}"
    );
    assert_eq!(text(&output.stderr), "");
}

#[cfg(target_os = "linux")]
#[test]
fn verify_exits_with_1_when_acknowledged_commits_are_missing() {
    let dir = scratch("lost");
    let acks = kill_after(&dir, 2, 5);
    // A run of the same seed acknowledges the same sequence numbers, so a
    // later one of them was never committed in `dir`.
    let later = kill_after(&scratch("lost-longer"), 2, acks.len() + 2);
    let acked = later[acks.len() + 1];
    let output = verify(&dir, 2, acked);
    assert_eq!(output.status.code(), Some(1));
    let stderr = text(&output.stderr);
    assert!(
        stderr.starts_with(
            "error: lost acknowledged commits: the database recovered through sequence "
        ) && stderr.ends_with(&format!(", but sequence {acked} was acknowledged\n")),
        "{stderr}"
    );
    assert_eq!(text(&output.stdout), "");
}

#[cfg(target_os = "linux")]
#[test]
fn a_directory_that_holds_a_database_is_refused() {
    let dir = scratch("reused");
    kill_after(&dir, 3, 1);
    let output = start(&dir, 3).wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = text(&output.stderr);
    assert!(
        stderr.starts_with("error: ") && stderr.contains(" already holds a database, at sequence "),
        "{stderr}"
    );
    assert_eq!(text(&output.stdout), "");
}

/// What the workload prints where `OsVfs` isn't built.
#[cfg(not(target_os = "linux"))]
const NO_OS_VFS: &str = "error: crash runs need OsVfs, the real filesystem, which is built on \
                         Linux only until roadmap tasks M1.3 (macOS) and M1.4 (Windows)\n";

#[cfg(not(target_os = "linux"))]
#[test]
fn a_run_exits_with_1_where_os_vfs_is_not_built() {
    let dir = scratch("no-os-vfs-run");
    let output = start(&dir, 1).wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stderr), NO_OS_VFS);
    assert_eq!(text(&output.stdout), "");
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
}

#[cfg(not(target_os = "linux"))]
#[test]
fn verify_exits_with_1_where_os_vfs_is_not_built() {
    let output = verify(&scratch("no-os-vfs-verify"), 1, 0);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(text(&output.stderr), NO_OS_VFS);
    assert_eq!(text(&output.stdout), "");
}

#[test]
fn a_command_line_it_does_not_understand_exits_with_2() {
    let output = workload().args(["--seed", "1"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = text(&output.stderr);
    assert!(
        stderr.starts_with("error: missing required option `--dir`\n\nusage: crash-workload "),
        "{stderr}"
    );
    assert_eq!(text(&output.stdout), "");
}

#[test]
fn help_prints_the_usage() {
    let output = workload().arg("--help").output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(
        text(&output.stdout).starts_with("usage: crash-workload --dir <d> --seed <s>"),
        "{}",
        text(&output.stdout)
    );
}
