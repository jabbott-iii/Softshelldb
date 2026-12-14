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

//! `cargo xtask crash`: kill runs of `crash-workload`, the binary in
//! `bench/`, and `--exhaustive`, which runs the storage engine's
//! crash-point tests at every sync point.
//!
//! A kill run repeats rounds until its time is up. Each round starts
//! `crash-workload` on a fresh directory, kills it after a random delay,
//! copies what the kill left, and runs `crash-workload --verify` on the
//! copy with the last sequence number the workload acknowledged. A round
//! the verifier fails, or whose workload ended before the kill, is a
//! finding: the directory the kill left moves to
//! `<target>/crash-findings/<seed>/`, and the run stops. The design is in
//! "Crash runs" in `docs/subsystems/cli-and-tools.md`.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use softshell_codec::json;
use softshell_codec::value::Value;
use softshell_core::clock::{Clock, SystemClock};
use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;

use crate::error::XtaskError;
use crate::metadata::Metadata;
use crate::workspace::Workspace;

/// How long a kill run lasts without `--minutes`: as long as the CI job
/// runs it.
pub(crate) const DEFAULT_MINUTES: u64 = 5;

/// A round's kill comes at a delay drawn from 0 up to this, in
/// milliseconds. The workload commits about every 7 ms on the ext4 file
/// system it was first run on, so most rounds kill it after tens of
/// commits, and a few before its first.
const MAX_DELAY_MS: u64 = 1000;

/// The PCG32 stream of each round's kill delay.
const DELAY_STREAM: u64 = 0xDE1A_4000;

/// How often a kill run prints its progress.
const PROGRESS_EVERY: Duration = Duration::from_secs(30);

/// The workload's binary.
const WORKLOAD: &str = "crash-workload";

/// `cargo test` of the crash-point tests, which `--exhaustive` runs.
const EXHAUSTIVE: [&str; 7] = [
    "test",
    "-p",
    "softshell-storage",
    "--test",
    "crash_points",
    "--offline",
    "--locked",
];

/// `cargo build` of the workload, in release mode, with a JSON message
/// for each artifact on stdout, which names the binary built. Diagnostics
/// go to stderr as cargo prints them.
const BUILD: [&str; 9] = [
    "build",
    "--release",
    "--offline",
    "--locked",
    "-p",
    "softshell-bench",
    "--bin",
    WORKLOAD,
    "--message-format=json-render-diagnostics",
];

/// What `cargo xtask crash` runs.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Crash {
    /// Kill runs for `minutes`, the first round's seed `seed` (from the
    /// clock if `None`).
    Kills {
        minutes: u64,
        seed: Option<u64>,
        ack: Ack,
    },
    /// The crash-point tests at every sync point, with `SOFTSHELL_SEED`
    /// set to `seed` if one is given.
    Exhaustive { seed: Option<u64> },
}

/// When the workload acknowledges a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ack {
    /// Once the commit returns: the real test.
    AfterCommit,
    /// Before the commit runs (`--ack-early`): a self-test, which a run
    /// must report as a finding.
    Early,
}

/// `--exhaustive`: the crash-point tests, crashing every sync point.
pub(crate) fn exhaustive_command(workspace: &Workspace, seed: Option<u64>) -> Command {
    let mut command = workspace.cargo();
    command
        .args(EXHAUSTIVE)
        .env("SOFTSHELL_CRASH_POINTS", "all");
    if let Some(seed) = seed {
        command.env("SOFTSHELL_SEED", seed.to_string());
    }
    command
}

/// The build of the workload.
pub(crate) fn build_command(workspace: &Workspace) -> Command {
    let mut command = workspace.cargo();
    command.args(BUILD);
    command
}

/// The path of the workload's binary, from the JSON messages that
/// [`build_command`] prints, one per line.
fn executable(messages: &str) -> Result<PathBuf, XtaskError> {
    for line in messages.lines() {
        let message = json::parse(line, Limits::default()).map_err(|source| XtaskError::Json {
            what: "a message of cargo build".to_owned(),
            source,
        })?;
        let Some(message) = message.as_object() else {
            continue;
        };
        let target = message
            .get("target")
            .and_then(Value::as_object)
            .and_then(|target| target.get("name"))
            .and_then(Value::as_str);
        if message.get("reason").and_then(Value::as_str) == Some("compiler-artifact")
            && target == Some(WORKLOAD)
            && let Some(path) = message.get("executable").and_then(Value::as_str)
        {
            return Ok(PathBuf::from(path));
        }
    }
    Err(XtaskError::Shape {
        what: "the output of cargo build".to_owned(),
        detail: format!("no message names the `{WORKLOAD}` binary"),
    })
}

/// A seed for a run without `--seed`: the time in nanoseconds, which the
/// run prints so it can be replayed.
fn clock_seed() -> u64 {
    SystemClock.now().as_nanos().cast_unsigned()
}

/// How long round `seed` waits before it kills the workload.
fn kill_delay(seed: u64) -> Duration {
    Duration::from_millis(Pcg32::new(seed, DELAY_STREAM).range(0..MAX_DELAY_MS))
}

/// What a workload acknowledged before its kill.
#[derive(Debug, Default, PartialEq, Eq)]
struct Acks {
    /// How many commits it acknowledged.
    count: u64,
    /// The last sequence number it acknowledged, or 0 for none.
    last: u64,
}

/// Reads the `ack <sequence>` lines a workload printed. A line the kill
/// cut short, with no newline, is not an acknowledgment. The workload
/// writes each line in one call, so that never happens on a pipe.
fn parse_acks(output: &[u8]) -> Result<Acks, XtaskError> {
    let shape = |detail: String| XtaskError::Shape {
        what: format!("the output of {WORKLOAD}"),
        detail,
    };
    let mut acks = Acks::default();
    let mut lines = output.split(|&byte| byte == b'\n');
    // The part after the last newline is empty or cut short.
    lines.next_back();
    for line in lines {
        let sequence = std::str::from_utf8(line)
            .ok()
            .and_then(|line| line.strip_prefix("ack "))
            .and_then(|n| n.parse::<u64>().ok())
            .ok_or_else(|| {
                shape(format!(
                    "`{}` is not an acknowledgment",
                    line.escape_ascii()
                ))
            })?;
        if sequence <= acks.last {
            return Err(shape(format!(
                "it acknowledged sequence {sequence} after {}",
                acks.last
            )));
        }
        acks.count += 1;
        acks.last = sequence;
    }
    Ok(acks)
}

/// Everything `stream` yields until its end.
fn read_all(mut stream: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// An [`XtaskError::Io`] for an error while doing `doing`.
fn io_error(doing: impl Into<String>) -> impl FnOnce(io::Error) -> XtaskError {
    let doing = doing.into();
    move |source| XtaskError::Io { doing, source }
}

/// Removes `dir` and everything in it, if it exists.
fn remove_dir(dir: &Path) -> Result<(), XtaskError> {
    match fs::remove_dir_all(dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => {
            Err(io_error(format!("removing {}", dir.display()))(err))
        }
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Copies the directory `from`, and every directory in it, to `to`. A
/// missing `from`, which a kill before the workload made its directory
/// leaves, copies nothing.
fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(from) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    fs::create_dir_all(to)?;
    for entry in entries {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Writes one line of the run's report.
fn report(out: &mut impl Write, line: &str) -> Result<(), XtaskError> {
    writeln!(out, "{line}").map_err(io_error("writing the report"))
}

/// `noun`, with an `s` unless `count` is 1.
fn plural(count: u64, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// How one round ended.
#[derive(Debug, PartialEq, Eq)]
enum Round {
    /// The kill came, and the verifier found every acknowledged commit;
    /// how many there were.
    Passed { acks: u64 },
    /// The workload ended before the kill, or the verifier failed; why.
    Finding(String),
}

/// A kill run: the workload's binary, where rounds work, and where
/// findings go.
pub(crate) struct Kills {
    workload: PathBuf,
    /// Each round works in `<rounds>/<seed>/`, removed once it passes.
    rounds: PathBuf,
    /// A finding's directory moves to `<findings>/<seed>/`.
    findings: PathBuf,
    /// [`Self::findings`], as the report names it.
    findings_shown: String,
    ack: Ack,
}

impl Kills {
    /// Round `seed`: start the workload, kill it, verify a copy of what it
    /// left.
    fn round(&self, seed: u64) -> Result<Round, XtaskError> {
        let dir = self.rounds.join(seed.to_string());
        remove_dir(&dir)?;
        let db = dir.join("db");
        let mut command = Command::new(&self.workload);
        command.arg("--dir").arg(&db).arg(format!("--seed={seed}"));
        if self.ack == Ack::Early {
            command.arg("--ack-early");
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(io_error(format!("starting {WORKLOAD}")))?;
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let delay = kill_delay(seed);
        // The readers end when the workload does, so the kill comes before
        // anything here can return.
        let (ended, killed, acks, errors) = thread::scope(|scope| {
            let acks = scope.spawn(move || read_all(stdout));
            let errors = scope.spawn(move || read_all(stderr));
            thread::sleep(delay);
            let ended = child.try_wait();
            let killed = child.kill().and_then(|()| child.wait());
            (ended, killed, acks.join(), errors.join())
        });
        let ended = ended.map_err(io_error(format!("checking on {WORKLOAD}")))?;
        killed.map_err(io_error(format!("killing {WORKLOAD}")))?;
        let reading = format!("reading the output of {WORKLOAD}");
        let acks = acks
            .expect("reading a pipe doesn't panic")
            .map_err(io_error(reading.clone()))?;
        let errors = errors
            .expect("reading a pipe doesn't panic")
            .map_err(io_error(reading))?;
        let acks = parse_acks(&acks)?;
        if let Some(status) = ended {
            return self.finding(
                seed,
                &dir,
                format!(
                    "{WORKLOAD} ended on its own ({status}) before the kill at {} ms, having \
                     acknowledged through sequence {}: {}",
                    delay.as_millis(),
                    acks.last,
                    String::from_utf8_lossy(&errors).trim()
                ),
            );
        }
        let copy = dir.join("verify");
        copy_dir(&db, &copy).map_err(io_error(format!("copying {}", db.display())))?;
        let verified = Command::new(&self.workload)
            .arg("--verify")
            .arg("--dir")
            .arg(&copy)
            .arg(format!("--seed={seed}"))
            .arg(format!("--acked={}", acks.last))
            .stdin(Stdio::null())
            .output()
            .map_err(io_error(format!("running {WORKLOAD} --verify")))?;
        if verified.status.success() {
            remove_dir(&dir)?;
            return Ok(Round::Passed { acks: acks.count });
        }
        let said = String::from_utf8_lossy(&verified.stderr);
        let said = said.trim();
        self.finding(
            seed,
            &dir,
            format!(
                "killed at {} ms, having acknowledged through sequence {}: {}",
                delay.as_millis(),
                acks.last,
                said.strip_prefix("error: ").unwrap_or(said)
            ),
        )
    }

    /// Moves the directory the kill left in round `seed`, in `dir`, to the
    /// findings, and removes the rest of `dir`.
    fn finding(&self, seed: u64, dir: &Path, why: String) -> Result<Round, XtaskError> {
        let saved = self.findings.join(seed.to_string());
        remove_dir(&saved)?;
        fs::create_dir_all(&self.findings)
            .map_err(io_error(format!("creating {}", self.findings.display())))?;
        let saving = format!("moving the database to {}", saved.display());
        match fs::rename(dir.join("db"), &saved) {
            Ok(()) => {}
            // The kill came before the workload made its directory.
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&saved).map_err(io_error(saving))?;
            }
            Err(err) => return Err(io_error(saving)(err)),
        }
        remove_dir(dir)?;
        Ok(Round::Finding(why))
    }

    /// Runs rounds from seed `first`, one after another, until `budget`
    /// has passed, and at least one; whether every round passed. Reports
    /// progress and the outcome to `out`.
    fn run(&self, out: &mut impl Write, first: u64, budget: Duration) -> Result<bool, XtaskError> {
        let start = Instant::now();
        let mut progress = PROGRESS_EVERY;
        let (mut kills, mut acks) = (0_u64, 0_u64);
        let mut seed = first;
        loop {
            match self.round(seed)? {
                Round::Passed { acks: count } => {
                    kills += 1;
                    acks = acks.saturating_add(count);
                }
                Round::Finding(why) => {
                    report(out, &format!("crash: seed {seed}: {why}"))?;
                    report(
                        out,
                        &format!(
                            "crash: the directory the kill left is in {}/{seed}/, and `cargo \
                             xtask crash --seed {seed}` replays its workload and kill delay",
                            self.findings_shown
                        ),
                    )?;
                    report(
                        out,
                        &format!(
                            "== crash: failed at seed {seed}, after {} that passed",
                            plural(kills, "kill")
                        ),
                    )?;
                    return Ok(false);
                }
            }
            let elapsed = start.elapsed();
            if elapsed >= budget {
                break;
            }
            if elapsed >= progress {
                report(
                    out,
                    &format!(
                        "crash: {} s, {}, {}",
                        elapsed.as_secs(),
                        plural(kills, "kill"),
                        plural(acks, "acknowledged commit")
                    ),
                )?;
                progress += PROGRESS_EVERY;
            }
            seed = seed.wrapping_add(1);
        }
        // Best effort: a run of another seed may still be using it.
        let _ = fs::remove_dir(&self.rounds);
        report(
            out,
            &format!(
                "== crash: passed: {}, {}, none lost",
                plural(kills, "kill"),
                plural(acks, "acknowledged commit")
            ),
        )?;
        Ok(true)
    }
}

/// `cargo xtask crash` without `--exhaustive`: builds the workload, then
/// runs rounds for `minutes`, the first with seed `seed`, and reports to
/// `out`; whether every round passed.
///
/// # Errors
///
/// [`XtaskError`] when cargo fails, or a round can't start, kill, or
/// verify the workload, or a file operation of the run fails.
pub(crate) fn kills(
    workspace: &Workspace,
    out: &mut impl Write,
    minutes: u64,
    seed: Option<u64>,
    ack: Ack,
) -> Result<bool, XtaskError> {
    let seed = seed.unwrap_or_else(clock_seed);
    report(
        out,
        &format!(
            "== crash: {} of kills from seed {seed} (`--seed {seed}` replays them)",
            plural(minutes, "minute")
        ),
    )?;
    report(out, &format!("crash: building {WORKLOAD} in release mode"))?;
    let metadata = Metadata::load(workspace)?;
    let workload = executable(&workspace.output(build_command(workspace))?)?;
    let findings = metadata.target_dir.join("crash-findings");
    let kills = Kills {
        workload,
        rounds: metadata.target_dir.join("crash-runs"),
        findings_shown: metadata.display(&findings),
        findings,
        ack,
    };
    kills.run(out, seed, Duration::from_secs(minutes.saturating_mul(60)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_acknowledgments() {
        assert_eq!(parse_acks(b"").unwrap(), Acks::default());
        assert_eq!(
            parse_acks(b"ack 3\nack 9\n").unwrap(),
            Acks { count: 2, last: 9 }
        );
        // A line with no newline is one the kill cut short.
        assert_eq!(
            parse_acks(b"ack 3\nack 1").unwrap(),
            Acks { count: 1, last: 3 }
        );
        assert_eq!(parse_acks(b"ack 1").unwrap(), Acks::default());
    }

    #[test]
    fn rejects_output_that_is_not_acknowledgments_in_order() {
        let detail = |output: &[u8]| match parse_acks(output) {
            Err(XtaskError::Shape { what, detail }) => {
                assert_eq!(what, "the output of crash-workload");
                detail
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(
            detail(b"ack 3\nack 3\n"),
            "it acknowledged sequence 3 after 3"
        );
        assert_eq!(detail(b"ack 0\n"), "it acknowledged sequence 0 after 0");
        assert_eq!(detail(b"hello\n"), "`hello` is not an acknowledgment");
        assert_eq!(detail(b"ack x\n"), "`ack x` is not an acknowledgment");
        assert_eq!(detail(b"ack -1\n"), "`ack -1` is not an acknowledgment");
        assert_eq!(detail(b"\n"), "`` is not an acknowledgment");
        assert_eq!(detail(b"ack 1\n\xFF\n"), "`\\xff` is not an acknowledgment");
    }

    #[test]
    fn kill_delays_are_below_a_second_and_replay_from_the_seed() {
        let delays: Vec<Duration> = (0..1000).map(kill_delay).collect();
        assert_eq!(delays, (0..1000).map(kill_delay).collect::<Vec<_>>());
        assert!(
            delays
                .iter()
                .all(|d| *d < Duration::from_millis(MAX_DELAY_MS))
        );
        // Spread over the whole range, not stuck at one end.
        assert!(delays.iter().any(|d| *d < Duration::from_millis(100)));
        assert!(delays.iter().any(|d| *d >= Duration::from_millis(900)));
    }

    #[test]
    fn finds_the_workload_in_cargo_build_messages() {
        let messages = concat!(
            r#"{"reason":"compiler-artifact","target":{"name":"softshell_storage","kind":["lib"]},"executable":null}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"crash-workload","kind":["bin"]},"executable":"/t/release/crash-workload"}"#,
            "\n",
            r#"{"reason":"build-finished","success":true}"#,
            "\n",
        );
        assert_eq!(
            executable(messages).unwrap(),
            PathBuf::from("/t/release/crash-workload")
        );
        let missing = r#"{"reason":"build-finished","success":true}"#;
        assert!(matches!(
            executable(missing),
            Err(XtaskError::Shape { detail, .. }) if detail == "no message names the `crash-workload` binary"
        ));
        assert!(matches!(
            executable("{not json"),
            Err(XtaskError::Json { .. })
        ));
    }

    #[test]
    fn exhaustive_runs_every_crash_point() {
        let workspace = Workspace::new();
        let env = |command: &Command| -> Vec<(String, Option<String>)> {
            command
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.map(|v| v.to_string_lossy().into_owned()),
                    )
                })
                .filter(|(k, _)| k.starts_with("SOFTSHELL_"))
                .collect()
        };
        let command = exhaustive_command(&workspace, None);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, EXHAUSTIVE);
        assert_eq!(
            env(&command),
            [("SOFTSHELL_CRASH_POINTS".to_owned(), Some("all".to_owned()))]
        );
        let mut seeded = env(&exhaustive_command(&workspace, Some(42)));
        seeded.sort();
        assert_eq!(
            seeded,
            [
                ("SOFTSHELL_CRASH_POINTS".to_owned(), Some("all".to_owned())),
                ("SOFTSHELL_SEED".to_owned(), Some("42".to_owned())),
            ]
        );
    }

    #[test]
    fn copies_a_directory_and_the_directories_in_it() {
        let root = std::env::temp_dir().join(format!("xtask-copy-dir-{}", std::process::id()));
        remove_dir(&root).unwrap();
        let from = root.join("from");
        fs::create_dir_all(from.join("tmp")).unwrap();
        fs::write(from.join("CURRENT"), b"MANIFEST-000002\n").unwrap();
        fs::write(from.join("tmp").join("000009.sst"), b"partial").unwrap();
        let to = root.join("to");
        copy_dir(&from, &to).unwrap();
        assert_eq!(fs::read(to.join("CURRENT")).unwrap(), b"MANIFEST-000002\n");
        assert_eq!(
            fs::read(to.join("tmp").join("000009.sst")).unwrap(),
            b"partial"
        );
        // A directory the workload never made copies to nothing.
        copy_dir(&root.join("missing"), &root.join("nothing")).unwrap();
        assert!(!root.join("nothing").exists());
        remove_dir(&root).unwrap();
        assert!(!root.exists());
    }

    #[test]
    fn plural_adds_an_s_unless_there_is_one() {
        assert_eq!(plural(0, "kill"), "0 kills");
        assert_eq!(plural(1, "kill"), "1 kill");
        assert_eq!(plural(2, "kill"), "2 kills");
    }
}
