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
//!
//! The workload runs over `OsVfs`, which is built on Linux only until
//! roadmap tasks M1.3 (macOS) and M1.4 (Windows), so the tests that run
//! `cargo xtask crash` run on Linux only (ADR-0022). The tests of
//! [`check_lost_ack`] run everywhere.

#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
use std::process::Command;

/// The target directory of these tests.
#[cfg(target_os = "linux")]
fn target() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("xtask-crash")
}

/// What one run printed, and how it exited.
#[cfg(target_os = "linux")]
struct Run {
    code: Option<i32>,
    stdout: String,
}

/// Runs `xtask crash <args>` on this workspace, as `cargo xtask` would.
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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

/// `noun`, with an `s` unless `count` is 1, as the run prints counts.
fn plural(count: u64, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// The seconds, kills, and acknowledged commits of `line`, if it is exactly
/// a progress line: `crash: <s> s, <k> kills, <a> acknowledged commits`.
fn progress(line: &str) -> Option<(u64, u64, u64)> {
    let words: Vec<&str> = line.split(' ').collect();
    let number = |at: usize| words.get(at)?.parse::<u64>().ok();
    let (secs, kills, acks) = (number(1)?, number(3)?, number(5)?);
    let exact = format!(
        "crash: {secs} s, {}, {}",
        plural(kills, "kill"),
        plural(acks, "acknowledged commit")
    );
    (exact == line).then_some((secs, kills, acks))
}

/// Checks what `crash --ack-early --minutes 1 --seed 1000` printed when it
/// found a lost commit and saved the database under `findings`, as the run
/// names that directory, and returns the seed of the round that found it.
///
/// Rounds slow down on a busy disk, so the finding can come after the run
/// has printed a progress line, which it does every 30 s. Each one must be
/// exact, come no sooner than its time, and count fewer kills than the
/// next and no more than passed before the finding.
fn check_lost_ack(stdout: &str, findings: &str) -> Result<u64, String> {
    let lines: Vec<&str> = stdout.lines().collect();
    let header = [
        "== crash: 1 minute of kills from seed 1000 (`--seed 1000` replays them)",
        "crash: building crash-workload in release mode",
    ];
    if lines.get(..2) != Some(&header[..]) {
        return Err("the run doesn't start with its header and the build".to_owned());
    }
    let Some(found_at) = lines.len().checked_sub(3).filter(|&at| at >= 2) else {
        return Err("the run printed no finding".to_owned());
    };
    let (between, finding) = lines.split_at(found_at);
    // `crash: seed <s>: killed at <d> ms, having acknowledged through
    // sequence <a>: lost acknowledged commits: …, but sequence <a> was
    // acknowledged`
    let (seed, why) = finding[0]
        .strip_prefix("crash: seed ")
        .and_then(|rest| rest.split_once(": killed at "))
        .ok_or_else(|| format!("not a finding: {}", finding[0]))?;
    let seed: u64 = seed.parse().map_err(|_| format!("not a seed: {seed}"))?;
    let passed = seed
        .checked_sub(1000)
        .ok_or_else(|| format!("seed {seed} is before the first, 1000"))?;
    let acked = why
        .split_once(" ms, having acknowledged through sequence ")
        .and_then(|(_, rest)| rest.split_once(": "))
        .map(|(acked, _)| acked)
        .ok_or_else(|| format!("no acknowledged sequence: {why}"))?;
    if !(why.contains(": lost acknowledged commits: the database recovered through sequence ")
        && why.ends_with(&format!(", but sequence {acked} was acknowledged")))
    {
        return Err(format!("not a lost acknowledged commit: {why}"));
    }
    let saved = format!(
        "crash: the directory the kill left is in {findings}/{seed}/, and `cargo xtask crash \
         --seed {seed}` replays its workload and kill delay"
    );
    if finding[1] != saved {
        return Err(format!("expected `{saved}`, found `{}`", finding[1]));
    }
    let failed = format!(
        "== crash: failed at seed {seed}, after {} that passed",
        plural(passed, "kill")
    );
    if finding[2] != failed {
        return Err(format!("expected `{failed}`, found `{}`", finding[2]));
    }
    let mut before = None;
    for (n, line) in (1_u64..).zip(&between[2..]) {
        let (secs, kills, acks) =
            progress(line).ok_or_else(|| format!("not a progress line: {line}"))?;
        let in_order = before.is_none_or(|(k, a)| k < kills && a <= acks);
        if secs < 30 * n || kills > passed || !in_order {
            return Err(format!("progress line {n} is out of place: {line}"));
        }
        before = Some((kills, acks));
    }
    Ok(seed)
}

/// Where [`check_lost_ack`]'s tests say findings went.
const FINDINGS: &str = "target/tmp/xtask-crash/crash-findings";

/// What `crash --ack-early --minutes 1 --seed 1000` printed on December 15,
/// 2026, with the reference machine's disk under heavy load: a progress
/// line, then a finding after five kills that passed.
const SLOW_LOST_ACK: &str = "\
== crash: 1 minute of kills from seed 1000 (`--seed 1000` replays them)
crash: building crash-workload in release mode
crash: 32 s, 5 kills, 63 acknowledged commits
crash: seed 1005: killed at 636 ms, having acknowledged through sequence 78: lost acknowledged \
commits: the database recovered through sequence 73, but sequence 78 was acknowledged
crash: the directory the kill left is in target/tmp/xtask-crash/crash-findings/1005/, and \
`cargo xtask crash --seed 1005` replays its workload and kill delay
== crash: failed at seed 1005, after 5 kills that passed
";

/// What the same run prints when its first round finds the lost commit.
const QUICK_LOST_ACK: &str = "\
== crash: 1 minute of kills from seed 1000 (`--seed 1000` replays them)
crash: building crash-workload in release mode
crash: seed 1000: killed at 212 ms, having acknowledged through sequence 31: lost acknowledged \
commits: the database recovered through sequence 30, but sequence 31 was acknowledged
crash: the directory the kill left is in target/tmp/xtask-crash/crash-findings/1000/, and \
`cargo xtask crash --seed 1000` replays its workload and kill delay
== crash: failed at seed 1000, after 0 kills that passed
";

#[test]
fn the_lost_ack_check_accepts_a_finding_after_progress_lines() {
    assert_eq!(check_lost_ack(SLOW_LOST_ACK, FINDINGS), Ok(1005));
}

#[test]
fn the_lost_ack_check_accepts_progress_lines_that_count_up() {
    let two = SLOW_LOST_ACK.replacen(
        "crash: 32 s, 5 kills, 63 acknowledged commits\n",
        "crash: 32 s, 4 kills, 50 acknowledged commits\n\
         crash: 61 s, 5 kills, 63 acknowledged commits\n",
        1,
    );
    assert_eq!(check_lost_ack(&two, FINDINGS), Ok(1005));
}

#[test]
fn the_lost_ack_check_accepts_a_finding_in_the_first_round() {
    assert_eq!(check_lost_ack(QUICK_LOST_ACK, FINDINGS), Ok(1000));
}

#[test]
fn the_lost_ack_check_rejects_output_that_is_off() {
    let progress = "crash: 32 s, 5 kills, 63 acknowledged commits\n";
    let changed = |to: &str| SLOW_LOST_ACK.replacen(progress, to, 1);
    let cases = [
        // Progress lines that aren't exact, too soon, or count too much.
        changed("crash: 32 s, 5 kill, 63 acknowledged commits\n"),
        changed("crash: 32 s, 5 kills, 63 acknowledged commits, none lost\n"),
        changed("crash: 29 s, 5 kills, 63 acknowledged commits\n"),
        changed("crash: 32 s, 6 kills, 63 acknowledged commits\n"),
        changed(&format!(
            "{progress}crash: 61 s, 5 kills, 70 acknowledged commits\n"
        )),
        changed(
            "crash: 32 s, 4 kills, 63 acknowledged commits\n\
             crash: 61 s, 5 kills, 60 acknowledged commits\n",
        ),
        changed(
            "crash: 32 s, 4 kills, 50 acknowledged commits\n\
             crash: 59 s, 5 kills, 63 acknowledged commits\n",
        ),
        changed("some other line\n"),
        // A finding that is missing, or whose lines are off.
        changed("").replace(
            "== crash: failed at seed 1005, after 5 kills that passed\n",
            "",
        ),
        SLOW_LOST_ACK.replace("after 5 kills", "after 4 kills"),
        SLOW_LOST_ACK.replace("crash-findings/1005/", "crash-findings/1004/"),
        SLOW_LOST_ACK.replace("but sequence 78", "but sequence 77"),
        SLOW_LOST_ACK.replace("seed 1000 (", "seed 1001 ("),
        QUICK_LOST_ACK.replace("seed 1000:", "seed 999:"),
    ];
    for stdout in cases {
        assert!(check_lost_ack(&stdout, FINDINGS).is_err(), "{stdout}");
    }
}

#[cfg(target_os = "linux")]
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
    let seed = check_lost_ack(&run.stdout, &shown(&findings))
        .unwrap_or_else(|why| panic!("{why}\n{}", run.stdout));
    let saved = findings.join(seed.to_string());
    // The database the kill left, before any reopen: an acknowledged
    // commit means the workload created it.
    for file in ["CURRENT", "IDENTITY", "LOCK"] {
        assert!(saved.join(file).is_file(), "{file} in {}", saved.display());
    }
    assert!(!saved.join("verify").exists());
    assert!(!target().join("crash-runs").join(seed.to_string()).exists());
    std::fs::remove_dir_all(&findings).unwrap();
}

#[cfg(target_os = "linux")]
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
