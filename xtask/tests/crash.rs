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

//! `cargo xtask crash` run the way people run it: the built binary on this
//! workspace, which builds `crash-workload` in release mode, kills it, and
//! verifies what each kill left.
//!
//! Cargo builds into a directory of these tests' own, so findings and
//! round directories never land in the workspace's `target/`. The first
//! run there builds the workload and its dependencies in release mode;
//! later runs reuse the build. The tests' seeds are far apart, so their
//! rounds never share a directory while they run at the same time.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The target directory of these tests.
fn target() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("xtask-crash")
}

/// What one run printed, and how it exited.
struct Run {
    code: Option<i32>,
    stdout: String,
}

/// Runs `xtask crash <args>` on this workspace, as `cargo xtask` would.
fn crash(args: &[&str]) -> Run {
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("crash")
        .args(args)
        .env("CARGO_MANIFEST_DIR", env!("CARGO_MANIFEST_DIR"))
        .env("CARGO_TARGET_DIR", target())
        .output()
        .expect("the xtask binary that cargo built for these tests starts");
    let stdout = String::from_utf8(output.stdout).expect("xtask prints UTF-8");
    let stderr = String::from_utf8(output.stderr).expect("xtask prints UTF-8");
    assert_eq!(stderr, "", "{stdout}");
    Run {
        code: output.status.code(),
        stdout,
    }
}

/// `target` as the run names it: relative to the workspace root.
fn shown(target: &Path) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("`xtask/` is in the workspace root");
    let relative = target
        .strip_prefix(root)
        .expect("CARGO_TARGET_TMPDIR is in the workspace's target directory");
    let parts: Vec<_> = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    parts.join("/")
}

#[test]
fn crash_runner_catches_lost_ack() {
    let findings = target().join("crash-findings");
    if findings.exists() {
        std::fs::remove_dir_all(&findings).unwrap();
    }
    // Rounds go on until one finds a lost commit, which a kill in the
    // pause after each early acknowledgment gives, or a minute passes.
    let run = crash(&["--ack-early", "--minutes", "1", "--seed", "1000"]);
    assert_eq!(run.code, Some(1), "{}", run.stdout);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(
        lines[..2],
        [
            "== crash: 1 minute of kills from seed 1000 (`--seed 1000` replays them)",
            "crash: building crash-workload in release mode",
        ],
        "{}",
        run.stdout
    );
    assert_eq!(lines.len(), 5, "{}", run.stdout);
    // `crash: seed <s>: killed at <d> ms, having acknowledged through
    // sequence <a>: lost acknowledged commits: …, but sequence <a> was
    // acknowledged`
    let (seed, why) = lines[2]
        .strip_prefix("crash: seed ")
        .and_then(|rest| rest.split_once(": killed at "))
        .unwrap_or_else(|| panic!("{}", lines[2]));
    let seed: u64 = seed.parse().unwrap();
    assert!(seed >= 1000, "{seed}");
    let acked = why
        .split_once(" ms, having acknowledged through sequence ")
        .and_then(|(_, rest)| rest.split_once(": "))
        .map(|(acked, _)| acked)
        .unwrap_or_else(|| panic!("{why}"));
    assert!(
        why.contains(": lost acknowledged commits: the database recovered through sequence ")
            && why.ends_with(&format!(", but sequence {acked} was acknowledged")),
        "{why}"
    );
    let saved = findings.join(seed.to_string());
    assert_eq!(
        lines[3],
        format!(
            "crash: the directory the kill left is in {}/{seed}/, and `cargo xtask crash \
             --seed {seed}` replays its workload and kill delay",
            shown(&findings)
        )
    );
    assert_eq!(
        lines[4],
        format!(
            "== crash: failed at seed {seed}, after {} that passed",
            match seed - 1000 {
                1 => "1 kill".to_owned(),
                passed => format!("{passed} kills"),
            }
        )
    );
    // The database the kill left, before any reopen: an acknowledged
    // commit means the workload created it.
    for file in ["CURRENT", "IDENTITY", "LOCK"] {
        assert!(saved.join(file).is_file(), "{file} in {}", saved.display());
    }
    assert!(!saved.join("verify").exists());
    assert!(!target().join("crash-runs").join(seed.to_string()).exists());
    std::fs::remove_dir_all(&findings).unwrap();
}

#[test]
fn a_run_reports_its_kills_and_acknowledged_commits() {
    let run = crash(&["--minutes", "0", "--seed", "1"]);
    assert_eq!(run.code, Some(0), "{}", run.stdout);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{}", run.stdout);
    assert_eq!(
        lines[0],
        "== crash: 0 minutes of kills from seed 1 (`--seed 1` replays them)"
    );
    // One round, whatever the delay: `--minutes 0` runs one. Its count of
    // commits depends on the disk: right after the build writes the
    // workload, a sync can take longer than the whole delay.
    lines[2]
        .strip_prefix("== crash: passed: 1 kill, ")
        .and_then(|rest| rest.split_once(' '))
        .map(|(count, rest)| {
            let noun = if count == "1" { "commit" } else { "commits" };
            assert_eq!(rest, format!("acknowledged {noun}, none lost"));
            count
        })
        .unwrap_or_else(|| panic!("{}", lines[2]))
        .parse::<u64>()
        .unwrap();
    assert!(!target().join("crash-runs").join("1").exists());
}

#[test]
fn a_kill_runs_options_dont_go_with_exhaustive() {
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["crash", "--exhaustive", "--minutes", "1"])
        .env("CARGO_MANIFEST_DIR", env!("CARGO_MANIFEST_DIR"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.starts_with("error: unknown option `--minutes`\n\nusage: cargo xtask <command>"),
        "{stderr}"
    );
    assert!(output.stdout.is_empty());
}
