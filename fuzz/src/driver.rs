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

//! The fuzz driver: it runs each target's seeds, then mutated seeds until
//! the target's time is up, and saves every input that panics, hangs, or
//! gets a wrong answer ("The fuzzer" in `docs/subsystems/cli-and-tools.md`).
//!
//! Each input runs on a worker thread inside `catch_unwind`, while the
//! driver waits at most `hang_after` (2 seconds in a real run) for its
//! outcome; an input that takes longer is a hang. A hang ends the run,
//! because the worker is still busy with that input and a thread can't be
//! stopped from outside; the process ends it by exiting.
//!
//! Before each input, the driver writes it to
//! `crashes/<target>/last-input.bin`, and it removes that file when the
//! target's run ends. So the file is left behind only when the process
//! died running an input, as a stack overflow or running out of memory
//! kills it, and it holds that input.

use std::any::Any;
use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use softshell_core::hash::fnv1a64;
use softshell_core::rng::Pcg32;

use crate::mutate;
use crate::targets::Target;

/// How long one input may run in a real run before it counts as a hang.
pub(crate) const HANG_AFTER: Duration = Duration::from_secs(2);

/// What a run does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    /// The folder that holds `corpus/` and `crashes/`: `fuzz/` in the
    /// workspace.
    pub(crate) dir: PathBuf,
    /// How long each target runs mutated inputs, after its seeds.
    pub(crate) budget: Duration,
    /// The seed of every target's mutations.
    pub(crate) seed: u64,
    /// How long one input may run before it counts as a hang.
    pub(crate) hang_after: Duration,
}

/// What a saved input did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// It made the target panic.
    Panic,
    /// It ran for longer than `hang_after`.
    Hang,
    /// The target returned an error: a wrong answer.
    Error,
}

impl Kind {
    /// The name that starts the saved file's name.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Panic => "panic",
            Self::Hang => "hang",
            Self::Error => "error",
        }
    }
}

/// An input that panicked, hung, or got a wrong answer, saved to a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Finding {
    /// The target's name.
    pub(crate) target: &'static str,
    /// What the input did.
    pub(crate) kind: Kind,
    /// The saved input: `crashes/<target>/<kind>-<hash>.bin` in the run's
    /// folder, where `<hash>` is the input's FNV-1a hash in 16 hex digits.
    pub(crate) path: PathBuf,
}

/// Why a run could not go on.
#[derive(Debug)]
pub(crate) enum FuzzError {
    /// Reading the seeds, writing an input, or printing failed.
    Io {
        /// What was being done, such as "reading the seeds in …".
        doing: String,
        /// The cause.
        source: io::Error,
    },
    /// A target's corpus folder holds no files.
    NoSeeds {
        /// The folder.
        dir: PathBuf,
    },
    /// The worker thread stopped while no input was running, which is a
    /// bug in the driver.
    WorkerStopped,
}

impl fmt::Display for FuzzError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { doing, .. } => f.write_str(doing),
            Self::NoSeeds { dir } => write!(
                f,
                "{} holds no seeds; every target needs at least one",
                dir.display()
            ),
            Self::WorkerStopped => f.write_str("the worker thread stopped between inputs"),
        }
    }
}

impl Error for FuzzError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::NoSeeds { .. } | Self::WorkerStopped => None,
        }
    }
}

/// The [`FuzzError::Io`] for an error while `doing` something.
fn io_error(doing: impl FnOnce() -> String) -> impl FnOnce(io::Error) -> FuzzError {
    move |source| FuzzError::Io {
        doing: doing(),
        source,
    }
}

/// Writes one line of the run's output.
fn say(out: &mut dyn Write, line: fmt::Arguments<'_>) -> Result<(), FuzzError> {
    writeln!(out, "{line}").map_err(io_error(|| "printing the run's output".to_owned()))
}

/// Runs `targets` in turn as `config` says, printing what happens to
/// `out`; the findings, at most one per target. A hang ends the run, and
/// the targets after it don't run.
///
/// # Errors
///
/// [`FuzzError`] if a target has no seeds, a file can't be read or
/// written, or `out` can't be written.
pub(crate) fn run(
    config: &Config,
    targets: &[Target],
    out: &mut dyn Write,
) -> Result<Vec<Finding>, FuzzError> {
    let mut findings = Vec::new();
    for (i, target) in targets.iter().enumerate() {
        let Some(finding) = run_target(config, target, out)? else {
            continue;
        };
        let hung = finding.kind == Kind::Hang;
        findings.push(finding);
        if hung {
            let skipped: Vec<&str> = targets.iter().skip(i + 1).map(|t| t.name).collect();
            if skipped.is_empty() {
                say(out, format_args!("fuzz: a hang ends the run"))?;
            } else {
                say(
                    out,
                    format_args!(
                        "fuzz: a hang ends the run; did not run: {}",
                        skipped.join(", ")
                    ),
                )?;
            }
            break;
        }
    }
    if findings.is_empty() {
        say(out, format_args!("fuzz: no findings"))?;
    } else {
        let names: Vec<&str> = findings.iter().map(|f| f.target).collect();
        say(out, format_args!("fuzz: findings in {}", names.join(", ")))?;
    }
    Ok(findings)
}

/// Runs one target: its seeds, then mutated seeds until its time is up or
/// an input makes a finding.
fn run_target(
    config: &Config,
    target: &Target,
    out: &mut dyn Write,
) -> Result<Option<Finding>, FuzzError> {
    let seeds = read_seeds(&config.dir, target.name)?;
    let mut runner = Runner::new(config, target)?;
    say(
        out,
        format_args!(
            "fuzz: {}: seeds: {}; mutations: {} s from --seed {}",
            target.name,
            seeds.len(),
            config.budget.as_secs(),
            config.seed
        ),
    )?;
    let started = Instant::now();
    let finding = fuzz(config, target, &seeds, &mut runner, out);
    let runs = runner.runs;
    runner.finish()?;
    let finding = finding?;
    if finding.is_none() {
        say(
            out,
            format_args!(
                "fuzz: {}: inputs: {runs} in {:.1} s; no findings",
                target.name,
                started.elapsed().as_secs_f64()
            ),
        )?;
    }
    Ok(finding)
}

/// The inputs of one target's run: each seed unchanged, then mutated
/// seeds until `config.budget` is spent. Stops at the first finding.
fn fuzz(
    config: &Config,
    target: &Target,
    seeds: &[Seed],
    runner: &mut Runner<'_>,
    out: &mut dyn Write,
) -> Result<Option<Finding>, FuzzError> {
    for seed in seeds {
        let source = Source::Seed(&seed.name);
        if let Some(finding) = runner.input(&seed.bytes, &source, out)? {
            return Ok(Some(finding));
        }
    }
    // The budget is for mutations, so it starts once the seeds have run. A
    // budget too large for an `Instant` runs until a finding.
    let deadline = Instant::now().checked_add(config.budget);
    // The target's name picks its stream, so `--target` replays the inputs
    // a run of every target made.
    let mut rng = Pcg32::new(config.seed, fnv1a64(target.name.as_bytes()));
    let mut input = Vec::new();
    let mut number: u64 = 0;
    while deadline.is_none_or(|deadline| Instant::now() < deadline) {
        mutate::next_input(&mut rng, seeds, &mut input);
        number += 1;
        if let Some(finding) = runner.input(&input, &Source::Mutated(number), out)? {
            return Ok(Some(finding));
        }
    }
    Ok(None)
}

/// A seed: its file's name and its bytes.
struct Seed {
    name: String,
    bytes: Vec<u8>,
}

impl AsRef<[u8]> for Seed {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// The files in `<dir>/corpus/<target>/`, sorted by name.
fn read_seeds(dir: &Path, target: &str) -> Result<Vec<Seed>, FuzzError> {
    let corpus = dir.join("corpus").join(target);
    let reading = || format!("reading the seeds in {}", corpus.display());
    let mut seeds = Vec::new();
    for entry in fs::read_dir(&corpus).map_err(io_error(reading))? {
        let path = entry.map_err(io_error(reading))?.path();
        if !path.is_file() {
            continue;
        }
        let bytes = fs::read(&path).map_err(io_error(|| format!("reading {}", path.display())))?;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        seeds.push(Seed { name, bytes });
    }
    if seeds.is_empty() {
        return Err(FuzzError::NoSeeds { dir: corpus });
    }
    seeds.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(seeds)
}

/// Where an input came from, for the output.
enum Source<'a> {
    /// The seed file of this name, unchanged.
    Seed(&'a str),
    /// The n-th mutated input of the run, from 1.
    Mutated(u64),
}

/// Runs one target's inputs and saves its findings.
struct Runner<'a> {
    target: &'a Target,
    /// `crashes/<target>/` in the run's folder.
    crashes: PathBuf,
    /// The run's folder as the output names it: its last component, such
    /// as `fuzz`, so paths read as they do from the workspace root.
    shown: String,
    last: LastInput,
    worker: Worker,
    hang_after: Duration,
    /// Inputs run so far.
    runs: u64,
}

impl<'a> Runner<'a> {
    fn new(config: &Config, target: &'a Target) -> Result<Self, FuzzError> {
        let crashes = config.dir.join("crashes").join(target.name);
        fs::create_dir_all(&crashes)
            .map_err(io_error(|| format!("creating {}", crashes.display())))?;
        let last = LastInput::create(crashes.join("last-input.bin"))?;
        let worker = Worker::spawn()?;
        let shown = config.dir.file_name().map_or_else(
            || config.dir.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        Ok(Self {
            target,
            crashes,
            shown,
            last,
            worker,
            hang_after: config.hang_after,
            runs: 0,
        })
    }

    /// Runs one input: the finding it makes, printed and saved, if any.
    fn input(
        &mut self,
        input: &[u8],
        source: &Source<'_>,
        out: &mut dyn Write,
    ) -> Result<Option<Finding>, FuzzError> {
        self.last.write(input)?;
        self.runs += 1;
        let (kind, detail) = match self.worker.run(self.target.run, input, self.hang_after)? {
            Outcome::Passed => return Ok(None),
            Outcome::Panicked(message) => (Kind::Panic, message),
            Outcome::Wrong(message) => (Kind::Error, message),
            Outcome::Hung => (
                Kind::Hang,
                format!("it ran for over {} ms", self.hang_after.as_millis()),
            ),
        };
        let file = format!("{}-{:016x}.bin", kind.name(), fnv1a64(input));
        let path = self.crashes.join(&file);
        fs::write(&path, input).map_err(io_error(|| format!("saving {}", path.display())))?;
        let name = self.target.name;
        let shown = &self.shown;
        let source = match source {
            Source::Seed(seed) => format!("seed {shown}/corpus/{name}/{seed}"),
            Source::Mutated(number) => format!("input {number}"),
        };
        say(
            out,
            format_args!("fuzz: {name}: {} on {source}: {detail}", kind.name()),
        )?;
        say(
            out,
            format_args!("fuzz: {name}: saved {shown}/crashes/{name}/{file}"),
        )?;
        Ok(Some(Finding {
            target: name,
            kind,
            path,
        }))
    }

    /// Removes `last-input.bin`, and stops the worker.
    fn finish(self) -> Result<(), FuzzError> {
        self.last.remove()?;
        self.worker.finish()
    }
}

/// `crashes/<target>/last-input.bin`, which holds the input running now.
struct LastInput {
    file: File,
    path: PathBuf,
}

impl LastInput {
    fn create(path: PathBuf) -> Result<Self, FuzzError> {
        let file =
            File::create(&path).map_err(io_error(|| format!("creating {}", path.display())))?;
        Ok(Self { file, path })
    }

    /// Replaces the file's contents with `input`. It isn't synced: the
    /// file must outlive the process, not the machine.
    fn write(&mut self, input: &[u8]) -> Result<(), FuzzError> {
        let len = u64::try_from(input.len()).unwrap_or(u64::MAX);
        self.file
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.file.write_all(input))
            .and_then(|()| self.file.set_len(len))
            .map_err(io_error(|| format!("writing {}", self.path.display())))
    }

    fn remove(self) -> Result<(), FuzzError> {
        // Closed first: Windows won't remove an open file.
        drop(self.file);
        fs::remove_file(&self.path)
            .map_err(io_error(|| format!("removing {}", self.path.display())))
    }
}

/// What one input did.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Passed,
    /// The target panicked, with this message.
    Panicked(String),
    /// The target returned this error: a wrong answer.
    Wrong(String),
    /// It ran longer than the driver waits.
    Hung,
}

/// One input for the worker, with the target to run it.
struct Job {
    run: fn(&[u8]) -> Result<(), String>,
    input: Vec<u8>,
}

/// The thread that runs inputs, so the driver can stop waiting for one
/// that hangs.
struct Worker {
    jobs: SyncSender<Job>,
    outcomes: Receiver<Outcome>,
    thread: JoinHandle<()>,
    /// Whether an input it was given is still running, after a hang.
    busy: bool,
}

impl Worker {
    fn spawn() -> Result<Self, FuzzError> {
        // One job and one outcome in flight at a time.
        let (jobs, job_queue) = mpsc::sync_channel::<Job>(1);
        let (outcome_sender, outcomes) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("fuzz-worker".to_owned())
            .spawn(move || {
                // Ends when the driver drops `jobs`.
                for job in job_queue {
                    let outcome = match panic::catch_unwind(|| (job.run)(&job.input)) {
                        Ok(Ok(())) => Outcome::Passed,
                        Ok(Err(message)) => Outcome::Wrong(message),
                        Err(payload) => Outcome::Panicked(panic_message(payload.as_ref())),
                    };
                    // After a hang the driver no longer listens.
                    if outcome_sender.send(outcome).is_err() {
                        break;
                    }
                }
            })
            .map_err(io_error(|| "starting the worker thread".to_owned()))?;
        Ok(Self {
            jobs,
            outcomes,
            thread,
            busy: false,
        })
    }

    /// Runs `run` on `input`, waiting at most `limit` for it.
    fn run(
        &mut self,
        run: fn(&[u8]) -> Result<(), String>,
        input: &[u8],
        limit: Duration,
    ) -> Result<Outcome, FuzzError> {
        let job = Job {
            run,
            input: input.to_vec(),
        };
        self.jobs.send(job).map_err(|_| FuzzError::WorkerStopped)?;
        match self.outcomes.recv_timeout(limit) {
            Ok(outcome) => Ok(outcome),
            Err(RecvTimeoutError::Timeout) => {
                self.busy = true;
                Ok(Outcome::Hung)
            }
            Err(RecvTimeoutError::Disconnected) => Err(FuzzError::WorkerStopped),
        }
    }

    /// Stops the thread and waits for it to end, unless it is still running
    /// a hung input. A thread can't be stopped from outside, so that one is
    /// left to finish the input, or to end when the process exits.
    fn finish(self) -> Result<(), FuzzError> {
        let Self {
            jobs,
            outcomes,
            thread,
            busy,
        } = self;
        drop(jobs);
        drop(outcomes);
        if busy {
            return Ok(());
        }
        thread.join().map_err(|_| FuzzError::WorkerStopped)
    }
}

/// The message a panic carries: the text of `panic!` and of failed
/// assertions, which is a `&str` or a `String`.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "a panic whose payload is not text".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seed files for a test corpus: each file's name and bytes.
    type Seeds<'a> = &'a [(&'a str, &'a [u8])];

    /// A fresh `fuzz` folder for one test, in the system's temporary
    /// folder, with `corpus/<target>/` holding `seeds` for each target.
    fn scratch(test: &str, corpora: &[(&str, Seeds<'_>)]) -> PathBuf {
        let root = std::env::temp_dir()
            .join(format!("softshell-fuzz-{}-{test}", std::process::id()))
            .join("fuzz");
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        for (target, seeds) in corpora {
            let corpus = root.join("corpus").join(target);
            fs::create_dir_all(&corpus).unwrap();
            for (name, bytes) in *seeds {
                fs::write(corpus.join(name), bytes).unwrap();
            }
        }
        root
    }

    /// Removes a [`scratch`] folder.
    fn clean(root: &Path) {
        fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }

    fn config(dir: &Path, budget: Duration) -> Config {
        Config {
            dir: dir.to_owned(),
            budget,
            seed: 7,
            hang_after: HANG_AFTER,
        }
    }

    /// Runs `targets` and returns the result and the output's lines.
    fn fuzz_run(
        config: &Config,
        targets: &[Target],
    ) -> (Result<Vec<Finding>, FuzzError>, Vec<String>) {
        let mut out = Vec::new();
        let result = run(config, targets, &mut out);
        let text = String::from_utf8(out).unwrap();
        (result, text.lines().map(str::to_owned).collect())
    }

    fn target(name: &'static str, run: fn(&[u8]) -> Result<(), String>) -> Target {
        Target {
            name,
            about: "a test target",
            run,
        }
    }

    /// Panics on exactly one input, the empty one, which no seed is but a
    /// few mutations of the seeds `a` and `bc` soon make, by deleting.
    fn panics_on_empty(input: &[u8]) -> Result<(), String> {
        if input.is_empty() {
            panic!("the input is empty");
        }
        Ok(())
    }

    fn wrong_on_bad(input: &[u8]) -> Result<(), String> {
        if input == b"bad" {
            return Err("`bad` gets a wrong answer".to_owned());
        }
        Ok(())
    }

    fn slow_on_slow(input: &[u8]) -> Result<(), String> {
        if input == b"slow" {
            thread::sleep(Duration::from_millis(500));
        }
        Ok(())
    }

    fn always_passes(_: &[u8]) -> Result<(), String> {
        Ok(())
    }

    fn saved_name(kind: Kind, input: &[u8]) -> String {
        format!("{}-{:016x}.bin", kind.name(), fnv1a64(input))
    }

    #[test]
    fn a_panicking_input_is_found_saved_and_named() {
        let seeds: Seeds<'_> = &[("a", b"a"), ("bc", b"bc")];
        let dir = scratch("panic", &[("boom", seeds)]);
        let boom = [target("boom", panics_on_empty)];
        let (result, lines) = fuzz_run(&config(&dir, Duration::from_secs(60)), &boom);

        let file = saved_name(Kind::Panic, b"");
        let path = dir.join("crashes").join("boom").join(&file);
        assert_eq!(
            result.unwrap(),
            [Finding {
                target: "boom",
                kind: Kind::Panic,
                path: path.clone()
            }]
        );
        assert_eq!(fs::read(&path).unwrap(), b"");
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!(
            lines[0],
            "fuzz: boom: seeds: 2; mutations: 60 s from --seed 7"
        );
        assert!(
            lines[1].starts_with("fuzz: boom: panic on input "),
            "{}",
            lines[1]
        );
        assert!(lines[1].ends_with(": the input is empty"), "{}", lines[1]);
        assert_eq!(
            lines[2],
            format!("fuzz: boom: saved fuzz/crashes/boom/{file}")
        );
        assert_eq!(lines[3], "fuzz: findings in boom");
        assert!(!dir.join("crashes/boom/last-input.bin").exists());
        clean(&dir);
    }

    #[test]
    fn the_same_seed_finds_the_same_input_at_the_same_point() {
        let seeds: Seeds<'_> = &[("a", b"a"), ("bc", b"bc")];
        let boom = [target("boom", panics_on_empty)];
        let first = scratch("replay-a", &[("boom", seeds)]);
        let second = scratch("replay-b", &[("boom", seeds)]);
        let (_, a) = fuzz_run(&config(&first, Duration::from_secs(60)), &boom);
        let (_, b) = fuzz_run(&config(&second, Duration::from_secs(60)), &boom);
        assert_eq!(a, b);
        clean(&first);
        clean(&second);
    }

    #[test]
    fn saved_finding_replays() {
        let seeds: Seeds<'_> = &[("a", b"a"), ("bc", b"bc")];
        let dir = scratch("saved", &[("boom", seeds)]);
        let boom = [target("boom", panics_on_empty)];
        let (found, _) = fuzz_run(&config(&dir, Duration::from_secs(60)), &boom);
        let found = found.unwrap();
        let [finding] = found.as_slice() else {
            panic!("{found:?}");
        };
        // Kept as a regression seed, it fails the same way with no
        // mutations at all.
        fs::copy(&finding.path, dir.join("corpus/boom/regression.bin")).unwrap();
        fs::remove_file(&finding.path).unwrap();
        let (replayed, lines) = fuzz_run(&config(&dir, Duration::ZERO), &boom);
        assert_eq!(replayed.unwrap(), found);
        let file = saved_name(Kind::Panic, b"");
        assert_eq!(
            lines,
            [
                "fuzz: boom: seeds: 3; mutations: 0 s from --seed 7".to_owned(),
                "fuzz: boom: panic on seed fuzz/corpus/boom/regression.bin: the input is empty"
                    .to_owned(),
                format!("fuzz: boom: saved fuzz/crashes/boom/{file}"),
                "fuzz: findings in boom".to_owned(),
            ]
        );
        assert_eq!(fs::read(&finding.path).unwrap(), b"");
        clean(&dir);
    }

    #[test]
    fn a_wrong_answer_is_saved_as_an_error() {
        let seeds: Seeds<'_> = &[("bad", b"bad")];
        let dir = scratch("wrong", &[("wrong", seeds)]);
        let (result, lines) = fuzz_run(
            &config(&dir, Duration::ZERO),
            &[target("wrong", wrong_on_bad)],
        );
        let file = saved_name(Kind::Error, b"bad");
        let path = dir.join("crashes/wrong").join(&file);
        assert_eq!(
            result.unwrap(),
            [Finding {
                target: "wrong",
                kind: Kind::Error,
                path: path.clone()
            }]
        );
        assert_eq!(fs::read(&path).unwrap(), b"bad");
        assert_eq!(
            lines,
            [
                "fuzz: wrong: seeds: 1; mutations: 0 s from --seed 7".to_owned(),
                "fuzz: wrong: error on seed fuzz/corpus/wrong/bad: `bad` gets a wrong answer"
                    .to_owned(),
                format!("fuzz: wrong: saved fuzz/crashes/wrong/{file}"),
                "fuzz: findings in wrong".to_owned(),
            ]
        );
        clean(&dir);
    }

    #[test]
    fn a_hang_is_saved_and_ends_the_run() {
        let slow: Seeds<'_> = &[("slow", b"slow")];
        let fine: Seeds<'_> = &[("x", b"x")];
        let dir = scratch("hang", &[("slow", slow), ("after", fine)]);
        let mut config = config(&dir, Duration::ZERO);
        config.hang_after = Duration::from_millis(50);
        let targets = [target("slow", slow_on_slow), target("after", always_passes)];
        let (result, lines) = fuzz_run(&config, &targets);
        let file = saved_name(Kind::Hang, b"slow");
        let path = dir.join("crashes/slow").join(&file);
        assert_eq!(
            result.unwrap(),
            [Finding {
                target: "slow",
                kind: Kind::Hang,
                path: path.clone()
            }]
        );
        assert_eq!(fs::read(&path).unwrap(), b"slow");
        assert_eq!(
            lines,
            [
                "fuzz: slow: seeds: 1; mutations: 0 s from --seed 7".to_owned(),
                "fuzz: slow: hang on seed fuzz/corpus/slow/slow: it ran for over 50 ms".to_owned(),
                format!("fuzz: slow: saved fuzz/crashes/slow/{file}"),
                "fuzz: a hang ends the run; did not run: after".to_owned(),
                "fuzz: findings in slow".to_owned(),
            ]
        );
        assert!(!dir.join("crashes/slow/last-input.bin").exists());
        assert!(!dir.join("crashes/after").exists());
        clean(&dir);
    }

    #[test]
    fn a_hang_in_the_last_target_names_none_skipped() {
        let slow: Seeds<'_> = &[("slow", b"slow")];
        let dir = scratch("hang-last", &[("slow", slow)]);
        let mut config = config(&dir, Duration::ZERO);
        config.hang_after = Duration::from_millis(50);
        let (result, lines) = fuzz_run(&config, &[target("slow", slow_on_slow)]);
        assert_eq!(result.unwrap().len(), 1);
        assert_eq!(lines[3], "fuzz: a hang ends the run");
        clean(&dir);
    }

    #[test]
    fn a_clean_run_reports_no_findings_and_leaves_no_files() {
        let seeds: Seeds<'_> = &[("y", b"y"), ("x", b"x")];
        let dir = scratch("clean", &[("first", seeds), ("second", seeds)]);
        let targets = [
            target("first", always_passes),
            target("second", always_passes),
        ];
        let (result, lines) = fuzz_run(&config(&dir, Duration::ZERO), &targets);
        assert_eq!(result.unwrap(), []);
        assert_eq!(lines.len(), 5, "{lines:?}");
        for (i, name) in [(0, "first"), (2, "second")] {
            assert_eq!(
                lines[i],
                format!("fuzz: {name}: seeds: 2; mutations: 0 s from --seed 7")
            );
            let done = &lines[i + 1];
            assert!(
                done.starts_with(&format!("fuzz: {name}: inputs: 2 in ")),
                "{done}"
            );
            assert!(done.ends_with(" s; no findings"), "{done}");
            let crashes = dir.join("crashes").join(name);
            assert_eq!(fs::read_dir(&crashes).unwrap().count(), 0);
        }
        assert_eq!(lines[4], "fuzz: no findings");
        clean(&dir);
    }

    #[test]
    fn mutations_run_until_the_budget_is_spent() {
        let seeds: Seeds<'_> = &[("x", b"x")];
        let dir = scratch("budget", &[("busy", seeds)]);
        let budget = Duration::from_millis(200);
        let started = Instant::now();
        let (result, lines) = fuzz_run(&config(&dir, budget), &[target("busy", always_passes)]);
        assert!(started.elapsed() >= budget);
        assert_eq!(result.unwrap(), []);
        let count: u64 = lines[1]
            .strip_prefix("fuzz: busy: inputs: ")
            .and_then(|rest| rest.split(' ').next())
            .unwrap()
            .parse()
            .unwrap();
        assert!(count > 1, "{lines:?}");
        clean(&dir);
    }

    #[test]
    fn seeds_run_in_file_name_order_and_folders_are_skipped() {
        let seeds: Seeds<'_> = &[("b", b"bad"), ("a", b"ok")];
        let dir = scratch("order", &[("wrong", seeds)]);
        fs::create_dir(dir.join("corpus/wrong/0-folder")).unwrap();
        let seeds = read_seeds(&dir, "wrong").unwrap();
        let names: Vec<&str> = seeds.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(seeds[0].bytes, b"ok");
        clean(&dir);
    }

    #[test]
    fn a_target_without_seeds_stops_the_run() {
        let dir = scratch("empty", &[("none", &[])]);
        let (result, lines) = fuzz_run(
            &config(&dir, Duration::ZERO),
            &[target("none", always_passes)],
        );
        let corpus = dir.join("corpus").join("none");
        assert!(matches!(result, Err(FuzzError::NoSeeds { dir }) if dir == corpus));
        assert_eq!(lines, Vec::<String>::new());
        clean(&dir);
    }

    #[test]
    fn a_missing_corpus_stops_the_run() {
        let dir = scratch("missing", &[("other", &[("x", b"x")])]);
        let (result, _) = fuzz_run(
            &config(&dir, Duration::ZERO),
            &[target("gone", always_passes)],
        );
        let err = result.unwrap_err();
        let corpus = dir.join("corpus").join("gone");
        assert_eq!(
            err.to_string(),
            format!("reading the seeds in {}", corpus.display())
        );
        assert!(
            matches!(&err, FuzzError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
        );
        clean(&dir);
    }

    #[test]
    fn panic_messages_are_read_from_text_payloads() {
        assert_eq!(panic_message(&"static text"), "static text");
        assert_eq!(panic_message(&String::from("owned text")), "owned text");
        assert_eq!(panic_message(&42_u32), "a panic whose payload is not text");
    }
}
