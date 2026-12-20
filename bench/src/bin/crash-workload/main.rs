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

#![forbid(unsafe_code)]

//! `crash-workload`, the program that `cargo xtask crash` kills.
//!
//! Run without `--verify`, it opens a database over the real filesystem
//! (`OsVfs`) and performs the workload a seed decides until it is killed:
//! commits under `SyncPolicy::Always`, with explicit flushes and reopens
//! among them, and a memtable and levels small enough that the flush
//! thread and the compaction threads run often. After each commit
//! returns, it prints `ack <sequence>`, the
//! commit's last sequence number, and flushes standard output, so the
//! runner knows which commits were promised durable when the kill came.
//!
//! Run with `--verify`, it reopens the database the kill left and checks
//! that it holds exactly the workload's state after the last acknowledged
//! commit or the one after it, which may have been durable before its
//! acknowledgment was printed, and that `Storage::check` finds no problem
//! in its files. Then it checks that the database takes a new commit and
//! keeps it across a reopen.
//!
//! Both modes need `OsVfs`, which is built on Linux only until roadmap tasks
//! M1.3 (macOS) and M1.4 (Windows). On other targets, a run or a verification
//! exits with code 1 and says so.
//!
//! Its design is in "Crash runs" in `docs/subsystems/cli-and-tools.md`.

mod workload;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
use std::io::{self, Write};
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use softshell_core::cli::{Args, CliError};
use softshell_core::error::Chain;
use softshell_core::limits::Limits;
use softshell_platform::vfs::Vfs;
use softshell_storage::batch::WriteBatch;
use softshell_storage::check::CheckReport;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{Snapshot, Storage, StorageOptions};
use softshell_storage::error::StorageError;
use softshell_storage::iter::{Direction, KeyRange};

use crate::workload::{KEYS, Model, Op, Step, Workload};

const USAGE: &str = "\
usage: crash-workload --dir <d> --seed <s> [--ack-early]
       crash-workload --verify --dir <d> --seed <s> --acked <n>

Without --verify, opens the database in <d>, which must hold none yet,
and commits the workload of seed <s> under SyncPolicy::Always until it is
killed, printing `ack <sequence>` after each commit returns.
--ack-early prints each ack before its commit runs, then pauses, so a
kill usually loses an acknowledged commit: a self-test of the runner.

With --verify, reopens the database in <d> and checks that it holds the
workload's state after the commit that ends at sequence <n> (0 for none)
or after the next one, and then that it keeps a new commit across a
reopen. This changes the database, so verify a copy to keep the original.

Exit status: 0 when verified, 1 when the workload or a check fails, 2 for
a command line not understood.
";

/// The memtable size: small, so commits switch memtables, and the flush
/// thread writes SST files while later commits run, every 30 or so.
const MEMTABLE_BYTES: usize = 16 * 1024;

/// The level-0 file count that makes a compaction due: every second flush
/// starts one.
const L0_COMPACTION_TRIGGER: NonZeroUsize = NonZeroUsize::new(2).expect("2 isn't 0");

/// Level 1's size target: about half of what the workload's 400 keys hold,
/// so level 1 compacts into level 2 too.
const L1_TARGET_BYTES: NonZeroU64 = NonZeroU64::new(32 * 1024).expect("32 KiB isn't 0");

/// The size at which a compaction starts a new file, so compactions write
/// several files.
const TARGET_FILE_BYTES: u64 = 16 * 1024;

/// The largest batch: far more than any commit of the workload needs.
const BATCH_BYTES: usize = 1 << 20;

/// How long `--ack-early` waits between an acknowledgment and its commit.
const EARLY_PAUSE: Duration = Duration::from_millis(20);

/// The key and value of the commit that `--verify` adds. No workload key
/// starts with `crash-workload`.
const VERIFY_KEY: &[u8] = b"crash-workload:verify";

/// See [`VERIFY_KEY`].
const VERIFY_VALUE: &[u8] = b"committed after recovery";

/// When the workload acknowledges a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ack {
    /// Once the commit returns, so it is durable: the real workload.
    AfterCommit,
    /// Before the commit runs: the runner's self-test.
    Early,
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Help,
    Run { dir: PathBuf, seed: u64, ack: Ack },
    Verify { dir: PathBuf, seed: u64, acked: u64 },
}

fn parse(mut args: Args) -> Result<Request, CliError> {
    if args.flag("--help")? || args.flag("-h")? {
        return Ok(Request::Help);
    }
    let verify = args.flag("--verify")?;
    let dir = PathBuf::from(args.required_value_os("--dir")?);
    let seed = args.required_value("--seed")?;
    let request = if verify {
        Request::Verify {
            dir,
            seed,
            acked: args.required_value("--acked")?,
        }
    } else {
        let ack = if args.flag("--ack-early")? {
            Ack::Early
        } else {
            Ack::AfterCommit
        };
        Request::Run { dir, seed, ack }
    };
    args.positionals()?.finish()?;
    Ok(request)
}

/// Why a run stopped, or a database failed verification.
#[derive(Debug)]
enum Failure {
    /// The storage engine returned an error while doing this. The error is
    /// boxed: on Windows a `StorageError` beside `doing` passes Clippy's
    /// 128-byte limit for an error (`result_large_err`).
    Storage {
        doing: &'static str,
        source: Box<StorageError>,
    },
    /// The database holds something other than the workload's state.
    Wrong(String),
    /// Standard output failed, as it does once the runner stops reading.
    Output(io::Error),
    /// This target has no `OsVfs` to open the database on:
    /// `softshell-platform` builds it on Linux only until roadmap tasks
    /// M1.3 (macOS) and M1.4 (Windows).
    NoOsVfs,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage { doing, source } => write!(f, "{doing}: {}", Chain::new(&**source)),
            Self::Wrong(message) => f.write_str(message),
            Self::Output(err) => write!(f, "writing to standard output: {err}"),
            Self::NoOsVfs => f.write_str(
                "crash runs need OsVfs, the real filesystem, which is built on Linux only \
                 until roadmap tasks M1.3 (macOS) and M1.4 (Windows)",
            ),
        }
    }
}

/// A [`Failure::Storage`] for an error that happened while doing `doing`.
fn storage(doing: &'static str) -> impl FnOnce(StorageError) -> Failure {
    move |source| Failure::Storage {
        doing,
        source: Box::new(source),
    }
}

/// The filesystem every run and verification opens the database on:
/// `OsVfs`, the real one.
fn real_fs() -> Result<Arc<dyn Vfs>, Failure> {
    os_vfs().ok_or(Failure::NoOsVfs)
}

// `OsVfs` is built on Linux only until roadmap tasks M1.3 (macOS) and M1.4
// (Windows), so `os_vfs` is gated on Linux (ADR-0022). It returns an
// `Option` rather than the error, so `Failure::NoOsVfs` is built on every
// target and is never dead code.
#[cfg(target_os = "linux")]
fn os_vfs() -> Option<Arc<dyn Vfs>> {
    Some(Arc::new(softshell_platform::os::OsVfs::new()))
}

#[cfg(not(target_os = "linux"))]
fn os_vfs() -> Option<Arc<dyn Vfs>> {
    None
}

/// How every run and verification opens the database.
fn open(vfs: &Arc<dyn Vfs>, dir: &Path) -> Result<Storage, Failure> {
    let mut options = StorageOptions::default();
    options.memtable_bytes = MEMTABLE_BYTES;
    options.l0_compaction_trigger = L0_COMPACTION_TRIGGER;
    options.l1_target_bytes = L1_TARGET_BYTES;
    options.target_file_bytes = TARGET_FILE_BYTES;
    options.background = BackgroundMode::Threads;
    Storage::open(Arc::clone(vfs), dir, options).map_err(storage("opening the database"))
}

/// `ops` as one batch.
fn batch(ops: &[Op]) -> Result<WriteBatch, Failure> {
    let mut batch = WriteBatch::new(BATCH_BYTES, &Limits::default());
    for op in ops {
        match op {
            Op::Put { key, value } => batch.put(key, value),
            Op::Delete { key } => batch.delete(key),
        }
        .map_err(storage("building a batch"))?;
    }
    Ok(batch)
}

/// Prints `ack <sequence>` and flushes it, so the runner reads it even if
/// the process is killed right after.
fn ack(out: &mut impl Write, sequence: u64) -> Result<(), Failure> {
    writeln!(out, "ack {sequence}")
        .and_then(|()| out.flush())
        .map_err(Failure::Output)
}

/// Performs the workload of `seed` in `dir` until the process is killed,
/// or until something fails, acknowledging commits to `out`.
fn run(
    vfs: &Arc<dyn Vfs>,
    dir: &Path,
    seed: u64,
    ack_mode: Ack,
    out: &mut impl Write,
) -> Result<Infallible, Failure> {
    let mut db = open(vfs, dir)?;
    let mut sequence = db.snapshot().sequence().get();
    if sequence != 0 {
        return Err(Failure::Wrong(format!(
            "{} already holds a database, at sequence {sequence}",
            dir.display()
        )));
    }
    let mut workload = Workload::new(seed);
    loop {
        match workload.next_step() {
            Step::Commit(ops) => {
                let count = u64::try_from(ops.len()).unwrap_or(u64::MAX);
                let end = sequence.saturating_add(count);
                let batch = batch(&ops)?;
                if ack_mode == Ack::Early {
                    ack(out, end)?;
                    thread::sleep(EARLY_PAUSE);
                }
                let last = db
                    .write(batch, SyncPolicy::Always)
                    .map_err(storage("committing"))?;
                if last.get() != end {
                    return Err(Failure::Wrong(format!(
                        "a commit of {count} operations after sequence {sequence} ended at \
                         sequence {}, not {end}",
                        last.get()
                    )));
                }
                if ack_mode == Ack::AfterCommit {
                    ack(out, end)?;
                }
                sequence = end;
            }
            Step::Flush => db.flush().map_err(storage("flushing"))?,
            Step::Reopen => {
                db.close().map_err(storage("closing the database"))?;
                db = open(vfs, dir)?;
            }
        }
    }
}

/// Checks the database in `dir`, left by a kill of the workload of `seed`
/// after it acknowledged sequence `acked`; what it found, for the runner's
/// log.
fn verify(vfs: &Arc<dyn Vfs>, dir: &Path, seed: u64, acked: u64) -> Result<String, Failure> {
    let db = open(vfs, dir)?;
    let at = db.snapshot();
    let recovered = at.sequence().get();
    if recovered < acked {
        return Err(Failure::Wrong(format!(
            "lost acknowledged commits: the database recovered through sequence {recovered}, \
             but sequence {acked} was acknowledged"
        )));
    }
    // `acked <= recovered`, so this replays no more commits than the
    // database holds.
    let mut workload = Workload::new(seed);
    let mut model = Model::default();
    while model.sequence() < acked {
        model.apply(&workload.next_commit());
    }
    if model.sequence() != acked {
        return Err(Failure::Wrong(format!(
            "sequence {acked} is not the end of a commit of the workload of seed {seed}"
        )));
    }
    if recovered > acked {
        model.apply(&workload.next_commit());
        if recovered != model.sequence() {
            return Err(Failure::Wrong(format!(
                "the database recovered through sequence {recovered}, which ends neither the \
                 last acknowledged commit ({acked}) nor the one after it ({})",
                model.sequence()
            )));
        }
    }
    compare(&db, &at, &model)?;
    sound(&db.check())?;
    drop(at);
    let added = keeps_a_new_commit(vfs, db, dir)?;
    Ok(format!(
        "verified: recovered through sequence {recovered}, acknowledged through {acked}; \
         a new commit at {added} survived a reopen"
    ))
}

/// Checks that `report`, of the recovered database, holds no problem.
fn sound(report: &CheckReport) -> Result<(), Failure> {
    if report.is_sound() {
        Ok(())
    } else {
        Err(Failure::Wrong(format!(
            "the check of the recovered database found problems: {report}"
        )))
    }
}

/// Checks that `db` at `at` holds exactly `model`'s keys and values: in a
/// forward scan, in a reverse scan, and in a point read of every key the
/// workload writes.
fn compare(db: &Storage, at: &Snapshot, model: &Model) -> Result<(), Failure> {
    let expected = model.state();
    let forward = scan(db, at, Direction::Forward)?;
    if let Some(pair) = forward.windows(2).find(|pair| pair[0].0 >= pair[1].0) {
        return Err(Failure::Wrong(format!(
            "the forward scan returned `{}` after `{}`",
            pair[1].0.escape_ascii(),
            pair[0].0.escape_ascii()
        )));
    }
    let found: BTreeMap<Vec<u8>, Vec<u8>> = forward.iter().cloned().collect();
    if let Some(difference) = first_difference(&found, expected) {
        return Err(Failure::Wrong(format!(
            "the forward scan at sequence {} differs from the workload's state: {difference}",
            model.sequence()
        )));
    }
    let mut reverse = scan(db, at, Direction::Reverse)?;
    reverse.reverse();
    if reverse != forward {
        return Err(Failure::Wrong(format!(
            "the reverse scan returned {} keys, not the forward scan's {} in reverse",
            reverse.len(),
            forward.len()
        )));
    }
    for index in 0..KEYS {
        let key = workload::key(index);
        let value = db.get(&key, at).map_err(storage("reading a key"))?;
        if value.as_ref() != expected.get(&key) {
            return Err(Failure::Wrong(format!(
                "a read of `{}` found {}, but the workload left {}",
                key.escape_ascii(),
                describe(value.as_deref()),
                describe(expected.get(&key).map(Vec::as_slice))
            )));
        }
    }
    Ok(())
}

/// Keys and their values, as a scan yields them.
type Entries = Vec<(Vec<u8>, Vec<u8>)>;

/// Every key and value in `db` at `at`, walked in `direction`.
fn scan(db: &Storage, at: &Snapshot, direction: Direction) -> Result<Entries, Failure> {
    db.iter(KeyRange::all(), at, direction)
        .map_err(storage("starting a scan"))?
        .collect::<Result<_, _>>()
        .map_err(storage("scanning"))
}

/// The first key, in key order, whose value differs between `found` and
/// `expected`, described for a message.
fn first_difference(
    found: &BTreeMap<Vec<u8>, Vec<u8>>,
    expected: &BTreeMap<Vec<u8>, Vec<u8>>,
) -> Option<String> {
    let mut keys: Vec<&Vec<u8>> = found.keys().chain(expected.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter().find_map(|key| {
        let (has, wants) = (found.get(key), expected.get(key));
        (has != wants).then(|| {
            format!(
                "`{}` holds {}, but the workload left {}",
                key.escape_ascii(),
                describe(has.map(Vec::as_slice)),
                describe(wants.map(Vec::as_slice))
            )
        })
    })
}

/// A value, for a message: its length and the commit that wrote it, which
/// its first 8 bytes name.
fn describe(value: Option<&[u8]>) -> String {
    let Some(value) = value else {
        return "no value".to_owned();
    };
    match value
        .get(..8)
        .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
    {
        Some(commit) => format!(
            "a value of length {} from commit {}",
            value.len(),
            u64::from_le_bytes(commit)
        ),
        None => format!("a value of length {}", value.len()),
    }
}

/// Commits [`VERIFY_KEY`], closes `db`, and checks that the reopened
/// database holds it; the commit's sequence number.
fn keeps_a_new_commit(vfs: &Arc<dyn Vfs>, db: Storage, dir: &Path) -> Result<u64, Failure> {
    let mut batch = WriteBatch::new(BATCH_BYTES, &Limits::default());
    batch
        .put(VERIFY_KEY, VERIFY_VALUE)
        .map_err(storage("building a batch"))?;
    let added = db
        .write(batch, SyncPolicy::Always)
        .map_err(storage("committing after recovery"))?;
    db.close().map_err(storage("closing the database"))?;
    let db = open(vfs, dir)?;
    let at = db.snapshot();
    let value = db.get(VERIFY_KEY, &at).map_err(storage("reading a key"))?;
    if at.sequence() != added || value.as_deref() != Some(VERIFY_VALUE) {
        return Err(Failure::Wrong(format!(
            "a commit at sequence {} after recovery reopened at sequence {} with {}",
            added.get(),
            at.sequence().get(),
            describe(value.as_deref())
        )));
    }
    drop(at);
    db.close().map_err(storage("closing the database"))?;
    Ok(added.get())
}

/// Writes `text` and a newline to standard output.
fn say(text: &str) -> Result<(), Failure> {
    writeln!(io::stdout(), "{text}").map_err(Failure::Output)
}

#[expect(
    clippy::print_stderr,
    reason = "printing is this binary's job (\"Workspace layout\" in `docs/01-architecture.md`); stdout goes through `say` and `ack`"
)]
fn main() -> ExitCode {
    let request = match parse(Args::from_env()) {
        Ok(request) => request,
        Err(err) => {
            eprintln!("error: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match request {
        Request::Help => say(USAGE.trim_end()),
        Request::Run { dir, seed, ack } => real_fs().and_then(|vfs| {
            run(&vfs, &dir, seed, ack, &mut io::stdout().lock()).map(|never| match never {})
        }),
        Request::Verify { dir, seed, acked } => real_fs()
            .and_then(|vfs| verify(&vfs, &dir, seed, acked))
            .and_then(|line| say(&line)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("error: {failure}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Request, CliError> {
        parse(Args::new(args.iter().copied()))
    }

    #[test]
    fn command_lines() {
        assert_eq!(
            parsed(&["--dir", "d", "--seed", "7"]),
            Ok(Request::Run {
                dir: PathBuf::from("d"),
                seed: 7,
                ack: Ack::AfterCommit,
            })
        );
        assert_eq!(
            parsed(&["--ack-early", "--seed=7", "--dir", "d"]),
            Ok(Request::Run {
                dir: PathBuf::from("d"),
                seed: 7,
                ack: Ack::Early,
            })
        );
        assert_eq!(
            parsed(&["--verify", "--dir", "d", "--seed", "7", "--acked", "0"]),
            Ok(Request::Verify {
                dir: PathBuf::from("d"),
                seed: 7,
                acked: 0,
            })
        );
        assert_eq!(parsed(&["--help"]), Ok(Request::Help));
        assert_eq!(parsed(&["-h", "--dir", "d"]), Ok(Request::Help));
    }

    #[test]
    fn rejects_command_lines_it_does_not_understand() {
        assert_eq!(
            parsed(&["--seed", "7"]),
            Err(CliError::MissingOption("--dir".to_owned()))
        );
        assert_eq!(
            parsed(&["--dir", "d"]),
            Err(CliError::MissingOption("--seed".to_owned()))
        );
        assert_eq!(
            parsed(&["--verify", "--dir", "d", "--seed", "7"]),
            Err(CliError::MissingOption("--acked".to_owned()))
        );
        // An acknowledgment comes from the runner, never to a verifier.
        assert_eq!(
            parsed(&[
                "--verify",
                "--dir",
                "d",
                "--seed",
                "7",
                "--acked",
                "0",
                "--ack-early"
            ]),
            Err(CliError::UnknownOption("--ack-early".to_owned()))
        );
        assert_eq!(
            parsed(&["--dir", "d", "--seed", "7", "--acked", "3"]),
            Err(CliError::UnknownOption("--acked".to_owned()))
        );
        assert!(matches!(
            parsed(&["--dir", "d", "--seed", "-1"]),
            Err(CliError::InvalidValue { option, .. }) if option == "--seed"
        ));
        assert_eq!(
            parsed(&["--dir", "d", "--seed", "7", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
    }

    #[test]
    fn first_difference_names_the_first_key_that_differs() {
        let map = |entries: &[(&[u8], &[u8])]| -> BTreeMap<Vec<u8>, Vec<u8>> {
            entries
                .iter()
                .map(|(k, v)| (k.to_vec(), v.to_vec()))
                .collect()
        };
        let commit_3 = [3, 0, 0, 0, 0, 0, 0, 0, 1, 9];
        let expected = map(&[(b"a", b"1"), (b"c", &commit_3)]);
        assert_eq!(first_difference(&expected, &expected), None);
        assert_eq!(
            first_difference(
                &map(&[(b"a", b"1"), (b"b", b"2"), (b"c", &commit_3)]),
                &expected
            ),
            Some("`b` holds a value of length 1, but the workload left no value".to_owned())
        );
        assert_eq!(
            first_difference(&map(&[(b"a", b"1")]), &expected),
            Some(
                "`c` holds no value, but the workload left a value of length 10 from commit 3"
                    .to_owned()
            )
        );
        assert_eq!(
            first_difference(&map(&[(b"a", b"1"), (b"\xFF", b"")]), &expected),
            Some(
                "`c` holds no value, but the workload left a value of length 10 from commit 3"
                    .to_owned()
            )
        );
        assert_eq!(
            first_difference(&map(&[(b"a", b"1"), (b"c", b"2"), (b"\xFF", b"")]), &expected),
            Some("`c` holds a value of length 1, but the workload left a value of length 10 from commit 3".to_owned())
        );
    }

    #[test]
    fn ack_prints_one_line_per_sequence() {
        let mut out = Vec::new();
        ack(&mut out, 0).unwrap();
        ack(&mut out, 18_446_744_073_709_551_615).unwrap();
        assert_eq!(out, b"ack 0\nack 18446744073709551615\n");
    }

    /// The seed of the tests below. The steps up to its 401st commit
    /// include flushes and a reopen, which the test that relies on it
    /// checks.
    const SEED: u64 = 11;

    fn mem() -> Arc<dyn Vfs> {
        Arc::new(softshell_platform::mem::MemVfs::new())
    }

    fn dir() -> &'static Path {
        Path::new("db")
    }

    /// The first `count` commits of [`SEED`].
    fn commits(count: usize) -> Vec<Vec<Op>> {
        let mut workload = Workload::new(SEED);
        (0..count).map(|_| workload.next_commit()).collect()
    }

    /// The sequence number each of the first `count` commits of [`SEED`]
    /// ends at.
    fn ends(count: usize) -> Vec<u64> {
        let mut model = Model::default();
        commits(count)
            .iter()
            .map(|ops| {
                model.apply(ops);
                model.sequence()
            })
            .collect()
    }

    /// The index of the first of [`SEED`]'s commits that `test` accepts.
    fn first_commit(test: impl Fn(&[Op]) -> bool) -> usize {
        commits(100)
            .iter()
            .position(|ops| test(ops))
            .expect("one of the first 100 commits passes")
    }

    /// The sequence number the commit before commit index `index` ends at.
    fn end_before(index: usize) -> u64 {
        index.checked_sub(1).map_or(0, |before| ends(index)[before])
    }

    /// A database in [`dir`] holding `commits`, closed.
    fn build(vfs: &Arc<dyn Vfs>, commits: &[Vec<Op>]) {
        let db = open(vfs, dir()).unwrap();
        for ops in commits {
            db.write(batch(ops).unwrap(), SyncPolicy::Always).unwrap();
        }
        db.close().unwrap();
    }

    /// What `verify` says when it accepts a database.
    fn verified(recovered: u64, acked: u64) -> String {
        format!(
            "verified: recovered through sequence {recovered}, acknowledged through {acked}; \
             a new commit at {} survived a reopen",
            recovered + 1
        )
    }

    /// The message of a [`Failure::Wrong`].
    fn wrong(result: Result<String, Failure>) -> String {
        match result {
            Err(Failure::Wrong(message)) => message,
            other => panic!("expected a wrong state, got {other:?}"),
        }
    }

    #[test]
    fn verify_accepts_the_state_after_the_last_acknowledged_commit() {
        let vfs = mem();
        build(&vfs, &commits(5));
        let end = ends(5);
        assert_eq!(
            verify(&vfs, dir(), SEED, end[4]).unwrap(),
            verified(end[4], end[4])
        );
    }

    #[test]
    fn verify_accepts_the_commit_after_the_last_acknowledged_one() {
        let vfs = mem();
        build(&vfs, &commits(5));
        let end = ends(5);
        assert_eq!(
            verify(&vfs, dir(), SEED, end[3]).unwrap(),
            verified(end[4], end[3])
        );
    }

    #[test]
    fn verify_accepts_a_database_killed_before_its_first_commit() {
        let vfs = mem();
        assert_eq!(verify(&vfs, dir(), SEED, 0).unwrap(), verified(0, 0));
    }

    #[test]
    fn verify_reports_lost_acknowledged_commits() {
        let vfs = mem();
        build(&vfs, &commits(3));
        let end = ends(5);
        assert_eq!(
            wrong(verify(&vfs, dir(), SEED, end[4])),
            format!(
                "lost acknowledged commits: the database recovered through sequence {}, but \
                 sequence {} was acknowledged",
                end[2], end[4]
            )
        );
    }

    #[test]
    fn verify_reports_a_state_past_the_commit_after_the_acknowledged_one() {
        let vfs = mem();
        build(&vfs, &commits(5));
        let end = ends(5);
        assert_eq!(
            wrong(verify(&vfs, dir(), SEED, end[2])),
            format!(
                "the database recovered through sequence {}, which ends neither the last \
                 acknowledged commit ({}) nor the one after it ({})",
                end[4], end[2], end[3]
            )
        );
    }

    #[test]
    fn verify_reports_part_of_a_commit() {
        let vfs = mem();
        let index = first_commit(|ops| ops.len() > 1);
        let mut part = commits(index + 1);
        part[index].truncate(1);
        build(&vfs, &part);
        let before = end_before(index);
        assert_eq!(
            wrong(verify(&vfs, dir(), SEED, before)),
            format!(
                "the database recovered through sequence {}, which ends neither the last \
                 acknowledged commit ({before}) nor the one after it ({})",
                before + 1,
                ends(index + 1)[index]
            )
        );
    }

    #[test]
    fn verify_reports_an_acknowledgment_that_ends_no_commit() {
        let vfs = mem();
        let index = first_commit(|ops| ops.len() > 1);
        build(&vfs, &commits(index + 1));
        let acked = end_before(index) + 1;
        assert_eq!(
            wrong(verify(&vfs, dir(), SEED, acked)),
            format!("sequence {acked} is not the end of a commit of the workload of seed {SEED}")
        );
    }

    #[test]
    fn verify_reports_a_value_the_workload_never_wrote() {
        let vfs = mem();
        // The last operation of the last commit, which nothing overwrites.
        let index = first_commit(|ops| matches!(ops.last(), Some(Op::Put { .. })));
        let mut changed = commits(index + 1);
        let Some(Op::Put { key, value }) = changed[index].last_mut() else {
            unreachable!("`first_commit` found a commit that ends with a put");
        };
        let key = key.clone();
        let length = value.len();
        value.push(0xAB);
        build(&vfs, &changed);
        let end = ends(index + 1)[index];
        let commit = index + 1;
        assert_eq!(
            wrong(verify(&vfs, dir(), SEED, end)),
            format!(
                "the forward scan at sequence {end} differs from the workload's state: `{}` \
                 holds a value of length {} from commit {commit}, but the workload left a value \
                 of length {length} from commit {commit}",
                key.escape_ascii(),
                length + 1
            )
        );
    }

    #[test]
    fn verify_fails_on_a_problem_the_check_reports() {
        assert!(sound(&CheckReport::default()).is_ok());
        let mut report = CheckReport::default();
        report.problems.push(StorageError::Corruption {
            file: dir().join("000007.sst"),
            offset: 0,
            detail: softshell_storage::error::CorruptionDetail::MissingFile,
        });
        let expected = format!("the check of the recovered database found problems: {report}");
        assert_eq!(wrong(sound(&report).map(|()| String::new())), expected);
    }

    #[test]
    fn verify_reports_a_database_that_does_not_open() {
        let vfs = mem();
        build(&vfs, &commits(3));
        let current = dir().join("CURRENT");
        vfs.remove(&current).unwrap();
        vfs.create_new(&current)
            .unwrap()
            .append(b"MANIFEST-junk\n")
            .unwrap();
        match verify(&vfs, dir(), SEED, 0) {
            Err(Failure::Storage {
                doing: "opening the database",
                source,
            }) if matches!(*source, StorageError::Corruption { .. }) => {}
            other => panic!("expected corruption at open, got {other:?}"),
        }
    }

    /// Standard output whose reader goes away after `limit` lines.
    struct Runner {
        text: Vec<u8>,
        limit: usize,
    }

    impl Runner {
        fn new(limit: usize) -> Self {
            Self {
                text: Vec::new(),
                limit,
            }
        }

        /// The sequence numbers acknowledged.
        fn acks(&self) -> Vec<u64> {
            String::from_utf8(self.text.clone())
                .unwrap()
                .lines()
                .map(|line| line.strip_prefix("ack ").unwrap().parse().unwrap())
                .collect()
        }
    }

    impl Write for Runner {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.text.iter().filter(|&&byte| byte == b'\n').count() >= self.limit {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.text.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn broken_pipe(failure: &Failure) -> bool {
        matches!(failure, Failure::Output(err) if err.kind() == io::ErrorKind::BrokenPipe)
    }

    #[test]
    fn run_acknowledges_each_commit_once_it_returns() {
        // The steps up to the 401st commit flush and reopen.
        let mut workload = Workload::new(SEED);
        let (mut commits, mut flushes, mut reopens) = (0, 0, 0);
        while commits < 401 {
            match workload.next_step() {
                Step::Commit(_) => commits += 1,
                Step::Flush => flushes += 1,
                Step::Reopen => reopens += 1,
            }
        }
        assert!(
            flushes > 0 && reopens > 0,
            "{flushes} flushes, {reopens} reopens"
        );

        let vfs = mem();
        let mut out = Runner::new(400);
        let failure = run(&vfs, dir(), SEED, Ack::AfterCommit, &mut out).unwrap_err();
        assert!(broken_pipe(&failure), "{failure:?}");
        assert_eq!(out.acks(), ends(400));
        // The 401st commit returned before its acknowledgment failed.
        let end = ends(401);
        assert_eq!(
            verify(&vfs, dir(), SEED, end[399]).unwrap(),
            verified(end[400], end[399])
        );
    }

    #[test]
    fn run_with_ack_early_acknowledges_each_commit_before_it_runs() {
        let vfs = mem();
        let mut out = Runner::new(2);
        let failure = run(&vfs, dir(), SEED, Ack::Early, &mut out).unwrap_err();
        assert!(broken_pipe(&failure), "{failure:?}");
        assert_eq!(out.acks(), ends(2));
        // The third acknowledgment failed before its commit ran.
        let end = ends(2);
        assert_eq!(
            verify(&vfs, dir(), SEED, end[1]).unwrap(),
            verified(end[1], end[1])
        );
    }

    #[test]
    fn run_refuses_a_directory_that_holds_a_database() {
        let vfs = mem();
        build(&vfs, &commits(1));
        let failure = run(&vfs, dir(), SEED, Ack::AfterCommit, &mut Runner::new(9)).unwrap_err();
        assert_eq!(
            failure.to_string(),
            format!("db already holds a database, at sequence {}", ends(1)[0])
        );
    }
}
