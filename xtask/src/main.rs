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

//! `cargo xtask`, the workspace's build automation: the nine guardrail
//! checks of `cargo xtask ci`, each one alone, `fuzz-smoke`, which runs
//! the fuzzer in `fuzz/`, and `crash`, which kills the crash workload in
//! `bench/` at random moments and checks what each kill left, and `bench`,
//! which runs the benchmark workloads in `bench/` and checks the budgets.
//!
//! Its design is in "`xtask`" in `docs/subsystems/cli-and-tools.md`, and
//! the checks are listed in "Guardrail checks" in `docs/04-quality.md`.
//! Roadmap task M8.2 will add the soak command.
//! It never uploads, publishes, reads a secret, or reaches the network:
//! every cargo command it runs is offline.
//!
//! Exit status: 0 when every check passed, 1 when a check found a problem
//! or could not run, 2 for a command line it does not understand.

mod check;
mod crash;
mod deps;
mod error;
mod features;
mod headers;
mod layers;
mod lexer;
mod metadata;
mod no_unsafe;
mod toml_keys;
mod workspace;

use std::io::Write;
use std::process::{Command, ExitCode};

use softshell_core::cli::{Args, CliError};
use softshell_core::error::Chain;

use crate::check::Finding;
use crate::crash::{Ack, Crash};
use crate::error::XtaskError;
use crate::metadata::Metadata;
use crate::workspace::Workspace;

/// `println!` that ends the process quietly, with status 1, when stdout is
/// gone (`cargo xtask ci | head`), instead of panicking.
macro_rules! say {
    ($($arg:tt)*) => {
        if writeln!(std::io::stdout(), $($arg)*).is_err() {
            std::process::exit(1);
        }
    };
}

const USAGE: &str = "\
usage: cargo xtask <command>

commands:
  ci        every check below, in this order: the pull-request gate
  deps      no crate from outside the workspace unless the user approved it
  layers    crates depend only as the dependency matrix allows
  headers   every source file starts with the license header
  unsafe    no crate contains `unsafe` code, and every crate forbids it
  features  docs/features.jsonc agrees with docs/roadmap.md
  fmt       cargo fmt --all --check
  clippy    cargo clippy, warnings as errors, then with --features dev*
  doc       cargo doc, warnings as errors, then with --features dev*
  test      cargo test --workspace, then with --features dev*
            * only if a member declares a `dev` feature
  fuzz-smoke [--target <t>] [--secs <n>] [--seed <s>]
            each fuzz target, or only <t>, for <n> seconds (default 60),
            built in release mode; findings go to fuzz/crashes/
  crash [--minutes <n>] [--seed <s>] [--ack-early]
            kill the crash workload at random moments for <n> minutes
            (default 5), and check that each database it left holds
            every acknowledged commit; findings go to
            target/crash-findings/. --ack-early is a self-test that
            must fail: the workload acknowledges commits too early
  crash --exhaustive [--seed <s>]
            the storage engine's crash-point tests at every sync point
  bench [<filter>] [--check]
            each benchmark workload, or those whose names contain
            <filter>, built in release mode; results go to
            target/bench/. --check also fails on a missed budget, and
            runs only on the reference machine in docs/00-overview.md
  help      this text

Exit status: 0 when every check passed, 1 when one found a problem or
could not run, 2 for a command line not understood. Cargo's own 101
means it could not build or resolve `xtask`.
";

/// A check `cargo xtask` runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Deps,
    Layers,
    Headers,
    Unsafe,
    Features,
    Fmt,
    Clippy,
    Doc,
    Test,
}

impl Step {
    /// Every check, in the order `ci` runs them: the quick ones first.
    const ALL: [Self; 9] = [
        Self::Deps,
        Self::Layers,
        Self::Headers,
        Self::Unsafe,
        Self::Features,
        Self::Fmt,
        Self::Clippy,
        Self::Doc,
        Self::Test,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Deps => "deps",
            Self::Layers => "layers",
            Self::Headers => "headers",
            Self::Unsafe => "unsafe",
            Self::Features => "features",
            Self::Fmt => "fmt",
            Self::Clippy => "clippy",
            Self::Doc => "doc",
            Self::Test => "test",
        }
    }

    /// Runs the check, printing what it finds; whether it passed.
    fn run(self, workspace: &Workspace) -> bool {
        say!("== {}", self.name());
        let result = match self {
            Self::Deps => deps::run(workspace),
            Self::Layers => layers::run(workspace),
            Self::Headers => headers::run(workspace),
            Self::Unsafe => no_unsafe::run(workspace),
            Self::Features => features::run(workspace),
            Self::Fmt => cargo_step(workspace, &FMT),
            Self::Clippy => with_dev(workspace, &CLIPPYS),
            Self::Doc => with_dev(workspace, &DOCS),
            Self::Test => with_dev(workspace, &TESTS),
        };
        match result {
            Ok(findings) if findings.is_empty() => {
                say!("ok");
                true
            }
            Ok(findings) => {
                for finding in &findings {
                    say!("{finding}");
                }
                let n = findings.len();
                say!("{n} problem{}", if n == 1 { "" } else { "s" });
                false
            }
            Err(err) => {
                say!("error: {}", Chain::new(&err));
                false
            }
        }
    }
}

/// A check that runs cargo: its arguments, and the environment it adds.
struct CargoStep {
    args: &'static [&'static str],
    env: &'static [(&'static str, &'static str)],
}

/// `fmt`. `cargo fmt` has no `--offline` or `--locked`; the
/// `CARGO_NET_OFFLINE` that [`Workspace::cargo`] sets keeps it offline.
const FMT: CargoStep = CargoStep {
    args: &["fmt", "--all", "--check"],
    env: &[],
};

/// `clippy`'s first command: the crates as they ship, with no features.
const CLIPPY: CargoStep = CargoStep {
    args: &[
        "clippy",
        "--workspace",
        "--all-targets",
        "--offline",
        "--locked",
        "--",
        "-D",
        "warnings",
    ],
    env: &[],
};

/// `clippy`'s second command: the same with the `dev` feature on, as
/// [`TEST_DEV`] describes, so the code `dev` adds is linted too.
const CLIPPY_DEV: CargoStep = CargoStep {
    args: &[
        "clippy",
        "--workspace",
        "--all-targets",
        "--features",
        "dev",
        "--offline",
        "--locked",
        "--",
        "-D",
        "warnings",
    ],
    env: &[],
};

/// `doc`'s first command: warnings, such as a broken intra-doc link, are
/// errors.
const DOC: CargoStep = CargoStep {
    args: &["doc", "--workspace", "--no-deps", "--offline", "--locked"],
    env: &[("RUSTDOCFLAGS", "-D warnings")],
};

/// `doc`'s second command: the same with the `dev` feature on, as docs.rs
/// builds a crate that lists `dev` in `[package.metadata.docs.rs]`.
const DOC_DEV: CargoStep = CargoStep {
    args: &[
        "doc",
        "--workspace",
        "--no-deps",
        "--features",
        "dev",
        "--offline",
        "--locked",
    ],
    env: &[("RUSTDOCFLAGS", "-D warnings")],
};

/// `test`'s first command: the crates as they ship, with no features.
const TEST: CargoStep = CargoStep {
    args: &["test", "--workspace", "--offline", "--locked"],
    env: &[],
};

/// `test`'s second command: the same tests with the `dev` feature on in
/// each member that declares it. `dev` adds code that only the engine's
/// own tests use, such as storage's memtable node counts, and the tests
/// that need it, such as `op_counts::memtable_insert_allocations`.
const TEST_DEV: CargoStep = CargoStep {
    args: &[
        "test",
        "--workspace",
        "--features",
        "dev",
        "--offline",
        "--locked",
    ],
    env: &[],
};

/// The commands of `clippy`, in order.
static CLIPPYS: [&CargoStep; 2] = [&CLIPPY, &CLIPPY_DEV];

/// The commands of `doc`, in order.
static DOCS: [&CargoStep; 2] = [&DOC, &DOC_DEV];

/// The commands of `test`, in order.
static TESTS: [&CargoStep; 2] = [&TEST, &TEST_DEV];

/// Runs a check's commands, `steps`, as [`dev_steps`] picks them, each
/// even after the other fails.
fn with_dev(
    workspace: &Workspace,
    steps: &'static [&'static CargoStep; 2],
) -> Result<Vec<Finding>, XtaskError> {
    let metadata = Metadata::load(workspace)?;
    cargo_steps(dev_steps(&metadata, steps), |step| {
        cargo_step(workspace, step)
    })
}

/// Of a check's commands, `steps`, the plain one and then the same with
/// `--features dev`: both if a member of the workspace `metadata`
/// describes declares a `dev` feature, and only the first otherwise,
/// because cargo rejects `--features dev` when no member declares it.
fn dev_steps(
    metadata: &Metadata,
    steps: &'static [&'static CargoStep; 2],
) -> &'static [&'static CargoStep] {
    let dev = metadata
        .members()
        .any(|package| package.features.iter().any(|feature| feature == "dev"));
    if dev { steps } else { &steps[..1] }
}

/// The cargo command of `step`, run in the workspace's root.
fn cargo_command(workspace: &Workspace, step: &CargoStep) -> Command {
    let mut command = workspace.cargo();
    command.args(step.args).envs(step.env.iter().copied());
    command
}

/// Runs `step` with its output shown; a finding if it fails.
fn cargo_step(workspace: &Workspace, step: &CargoStep) -> Result<Vec<Finding>, XtaskError> {
    let line = format!("cargo {}", step.args.join(" "));
    let status = cargo_command(workspace, step)
        .status()
        .map_err(|source| XtaskError::Io {
            doing: format!("running `{line}`"),
            source,
        })?;
    Ok(if status.success() {
        Vec::new()
    } else {
        vec![Finding::new("", format!("`{line}` failed ({status})"))]
    })
}

/// Runs each of `steps` with `run`, even after one fails, and gathers
/// their findings. An error, such as cargo failing to start, ends the
/// run, because the next command would meet it too.
fn cargo_steps(
    steps: &[&CargoStep],
    mut run: impl FnMut(&CargoStep) -> Result<Vec<Finding>, XtaskError>,
) -> Result<Vec<Finding>, XtaskError> {
    let mut findings = Vec::new();
    for step in steps {
        findings.extend(run(step)?);
    }
    Ok(findings)
}

/// Runs every step in `steps` with `run`, even after one fails; the names
/// of those that failed.
fn failed_steps(steps: &[Step], mut run: impl FnMut(Step) -> bool) -> Vec<&'static str> {
    let mut failed = Vec::new();
    for &step in steps {
        if !run(step) {
            failed.push(step.name());
        }
    }
    failed
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Help,
    Ci,
    One(Step),
    FuzzSmoke(FuzzOptions),
    Crash(Crash),
    Bench(BenchOptions),
}

/// The options `fuzz-smoke` passes on to the fuzzer, which checks them.
#[derive(Debug, Default, PartialEq, Eq)]
struct FuzzOptions {
    target: Option<String>,
    secs: Option<u64>,
    seed: Option<u64>,
}

/// The options `bench` passes on to `softshell-bench`, which checks them.
#[derive(Debug, Default, PartialEq, Eq)]
struct BenchOptions {
    /// Only the workloads whose names contain it.
    filter: Option<String>,
    /// Whether to check the budgets too.
    check: bool,
}

/// `bench`: the benchmark workloads, built in release mode and run with
/// `options`. The filter comes after a `--`, so one that starts with `-`
/// stays a filter.
fn bench_command(workspace: &Workspace, options: &BenchOptions) -> Command {
    let mut command = workspace.cargo();
    command.args([
        "run",
        "--release",
        "--offline",
        "--locked",
        "-p",
        "softshell-bench",
        "--bin",
        "softshell-bench",
        "--",
    ]);
    if options.check {
        command.arg("--check");
    }
    if let Some(filter) = &options.filter {
        command.args(["--", filter]);
    }
    command
}

/// Runs the benchmarks with their output shown. When `softshell-bench`
/// doesn't understand its command line, such as a filter that matches no
/// workload, it says why and exits with status 2, which this passes on.
fn bench(workspace: &Workspace, options: &BenchOptions) -> ExitCode {
    say!("== bench");
    match bench_command(workspace, options).status() {
        Ok(status) if status.success() => {
            say!("== bench: passed");
            ExitCode::SUCCESS
        }
        Ok(status) if status.code() == Some(2) => ExitCode::from(2),
        Ok(status) => {
            say!("== bench: failed ({status})");
            ExitCode::FAILURE
        }
        Err(err) => {
            say!("error: running cargo: {err}");
            ExitCode::FAILURE
        }
    }
}

/// `fuzz-smoke`: the fuzzer, built in release mode and run with `options`.
/// The `--key=value` form keeps a value that starts with `-` a value.
fn fuzz_command(workspace: &Workspace, options: &FuzzOptions) -> Command {
    let mut command = workspace.cargo();
    command.args([
        "run",
        "--release",
        "--offline",
        "--locked",
        "-p",
        "softshell-fuzz",
        "--",
    ]);
    if let Some(target) = &options.target {
        command.arg(format!("--target={target}"));
    }
    if let Some(secs) = options.secs {
        command.arg(format!("--secs={secs}"));
    }
    if let Some(seed) = options.seed {
        command.arg(format!("--seed={seed}"));
    }
    command
}

/// Runs the fuzzer with its output shown. When it doesn't understand its
/// command line, such as an unknown target, it says why and exits with
/// status 2, which this passes on.
fn fuzz_smoke(workspace: &Workspace, options: &FuzzOptions) -> ExitCode {
    say!("== fuzz-smoke");
    match fuzz_command(workspace, options).status() {
        Ok(status) if status.success() => {
            say!("== fuzz-smoke: passed");
            ExitCode::SUCCESS
        }
        Ok(status) if status.code() == Some(2) => ExitCode::from(2),
        Ok(status) => {
            say!("== fuzz-smoke: failed ({status})");
            ExitCode::FAILURE
        }
        Err(err) => {
            say!("error: running cargo: {err}");
            ExitCode::FAILURE
        }
    }
}

/// `crash`: the crash-point tests at every sync point, or kill runs.
fn crash(workspace: &Workspace, request: &Crash) -> ExitCode {
    let passed = match *request {
        Crash::Exhaustive { seed } => {
            say!("== crash --exhaustive");
            match crash::exhaustive_command(workspace, seed).status() {
                Ok(status) if status.success() => {
                    say!("== crash: every crash point passed");
                    true
                }
                Ok(status) => {
                    say!("== crash: failed ({status})");
                    false
                }
                Err(err) => {
                    say!("error: running cargo: {err}");
                    false
                }
            }
        }
        Crash::Kills { minutes, seed, ack } => {
            let result = crash::kills(workspace, &mut std::io::stdout(), minutes, seed, ack);
            result.unwrap_or_else(|err| {
                say!("error: {}", Chain::new(&err));
                false
            })
        }
    };
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn parse(mut args: Args) -> Result<Request, CliError> {
    let name = args.subcommand()?;
    // `--help` or `-h` anywhere asks for the usage.
    if args.flag("--help")? || args.flag("-h")? {
        return Ok(Request::Help);
    }
    let name = name.ok_or(CliError::MissingCommand)?;
    let request = match name.as_str() {
        "help" => Request::Help,
        "ci" => Request::Ci,
        "fuzz-smoke" => Request::FuzzSmoke(FuzzOptions {
            target: args.value("--target")?,
            secs: args.value("--secs")?,
            seed: args.value("--seed")?,
        }),
        // Only the options of the kind of run asked for are read, so
        // `--minutes` with `--exhaustive` is an unknown option.
        "bench" => {
            let check = args.flag("--check")?;
            let mut positionals = args.positionals()?;
            let filter = positionals.optional("filter")?;
            positionals.finish()?;
            return Ok(Request::Bench(BenchOptions { filter, check }));
        }
        "crash" => Request::Crash(if args.flag("--exhaustive")? {
            Crash::Exhaustive {
                seed: args.value("--seed")?,
            }
        } else {
            Crash::Kills {
                minutes: args.value("--minutes")?.unwrap_or(crash::DEFAULT_MINUTES),
                seed: args.value("--seed")?,
                ack: if args.flag("--ack-early")? {
                    Ack::Early
                } else {
                    Ack::AfterCommit
                },
            }
        }),
        _ => Step::ALL
            .into_iter()
            .find(|step| step.name() == name)
            .map(Request::One)
            .ok_or(CliError::UnknownCommand(name))?,
    };
    args.positionals()?.finish()?;
    Ok(request)
}

#[expect(
    clippy::print_stderr,
    reason = "printing is this binary's job (\"Workspace layout\" in `docs/01-architecture.md`); stdout goes through `say!`"
)]
fn main() -> ExitCode {
    let request = match parse(Args::from_env()) {
        Ok(request) => request,
        Err(err) => {
            eprintln!("error: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let workspace = Workspace::new();
    let passed = match request {
        Request::Help => {
            say!("{}", USAGE.trim_end());
            return ExitCode::SUCCESS;
        }
        Request::One(step) => step.run(&workspace),
        Request::FuzzSmoke(options) => return fuzz_smoke(&workspace, &options),
        Request::Crash(request) => return crash(&workspace, &request),
        Request::Bench(options) => return bench(&workspace, &options),
        Request::Ci => {
            say!("== ci: checking {}", workspace.root().display());
            let failed = failed_steps(&Step::ALL, |step| step.run(&workspace));
            if failed.is_empty() {
                say!("== ci: all {} checks passed", Step::ALL.len());
            } else {
                say!(
                    "== ci: {} of {} checks failed: {}",
                    failed.len(),
                    Step::ALL.len(),
                    failed.join(", ")
                );
            }
            failed.is_empty()
        }
    };
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::Metadata;

    fn parsed(args: &[&str]) -> Result<Request, CliError> {
        parse(Args::new(args.iter().copied()))
    }

    #[test]
    fn command_lines() {
        assert_eq!(parsed(&["ci"]), Ok(Request::Ci));
        assert_eq!(parsed(&["help"]), Ok(Request::Help));
        assert_eq!(parsed(&["deps", "--help"]), Ok(Request::Help));
        assert_eq!(parsed(&["--help"]), Ok(Request::Help));
        assert_eq!(parsed(&["-h"]), Ok(Request::Help));
        for step in Step::ALL {
            assert_eq!(parsed(&[step.name()]), Ok(Request::One(step)));
        }
        assert_eq!(parsed(&[]), Err(CliError::MissingCommand));
        assert_eq!(
            parsed(&["nope"]),
            Err(CliError::UnknownCommand("nope".to_owned()))
        );
        assert_eq!(
            parsed(&["unsafe-audit"]),
            Err(CliError::UnknownCommand("unsafe-audit".to_owned()))
        );
        assert_eq!(
            parsed(&["deps", "--fix"]),
            Err(CliError::UnknownOption("--fix".to_owned()))
        );
        assert_eq!(
            parsed(&["deps", "extra"]),
            Err(CliError::UnexpectedArgument("extra".to_owned()))
        );
        assert_eq!(
            parsed(&["deps", "--secs", "1"]),
            Err(CliError::UnknownOption("--secs".to_owned()))
        );
    }

    #[test]
    fn fuzz_smoke_command_lines() {
        assert_eq!(
            parsed(&["fuzz-smoke"]),
            Ok(Request::FuzzSmoke(FuzzOptions::default()))
        );
        assert_eq!(
            parsed(&["fuzz-smoke", "--target", "json", "--secs", "30", "--seed=7"]),
            Ok(Request::FuzzSmoke(FuzzOptions {
                target: Some("json".to_owned()),
                secs: Some(30),
                seed: Some(7),
            }))
        );
        assert_eq!(parsed(&["fuzz-smoke", "-h"]), Ok(Request::Help));
        assert!(matches!(
            parsed(&["fuzz-smoke", "--secs", "-5"]),
            Err(CliError::InvalidValue { option, .. }) if option == "--secs"
        ));
        assert_eq!(
            parsed(&["fuzz-smoke", "--minutes", "5"]),
            Err(CliError::UnknownOption("--minutes".to_owned()))
        );
        assert_eq!(
            parsed(&["fuzz-smoke", "json"]),
            Err(CliError::UnexpectedArgument("json".to_owned()))
        );
    }

    #[test]
    fn crash_command_lines() {
        assert_eq!(
            parsed(&["crash"]),
            Ok(Request::Crash(Crash::Kills {
                minutes: 5,
                seed: None,
                ack: Ack::AfterCommit,
            }))
        );
        assert_eq!(
            parsed(&["crash", "--minutes", "0", "--seed=7", "--ack-early"]),
            Ok(Request::Crash(Crash::Kills {
                minutes: 0,
                seed: Some(7),
                ack: Ack::Early,
            }))
        );
        assert_eq!(
            parsed(&["crash", "--exhaustive"]),
            Ok(Request::Crash(Crash::Exhaustive { seed: None }))
        );
        assert_eq!(
            parsed(&["crash", "--seed", "9", "--exhaustive"]),
            Ok(Request::Crash(Crash::Exhaustive { seed: Some(9) }))
        );
        assert_eq!(parsed(&["crash", "--help"]), Ok(Request::Help));
        // A kill run's options don't go with `--exhaustive`.
        assert_eq!(
            parsed(&["crash", "--exhaustive", "--minutes", "5"]),
            Err(CliError::UnknownOption("--minutes".to_owned()))
        );
        assert_eq!(
            parsed(&["crash", "--exhaustive", "--ack-early"]),
            Err(CliError::UnknownOption("--ack-early".to_owned()))
        );
        assert!(matches!(
            parsed(&["crash", "--minutes", "-1"]),
            Err(CliError::InvalidValue { option, .. }) if option == "--minutes"
        ));
        assert_eq!(
            parsed(&["crash", "--secs", "5"]),
            Err(CliError::UnknownOption("--secs".to_owned()))
        );
        assert_eq!(
            parsed(&["crash", "5"]),
            Err(CliError::UnexpectedArgument("5".to_owned()))
        );
    }

    #[test]
    fn bench_command_lines() {
        assert_eq!(
            parsed(&["bench"]),
            Ok(Request::Bench(BenchOptions::default()))
        );
        assert_eq!(
            parsed(&["bench", "point_read", "--check"]),
            Ok(Request::Bench(BenchOptions {
                filter: Some("point_read".to_owned()),
                check: true,
            }))
        );
        assert_eq!(
            parsed(&["bench", "--check", "--", "-odd"]),
            Ok(Request::Bench(BenchOptions {
                filter: Some("-odd".to_owned()),
                check: true,
            }))
        );
        assert_eq!(parsed(&["bench", "--help"]), Ok(Request::Help));
        assert_eq!(
            parsed(&["bench", "a", "b"]),
            Err(CliError::UnexpectedArgument("b".to_owned()))
        );
        assert_eq!(
            parsed(&["bench", "--secs", "5"]),
            Err(CliError::UnknownOption("--secs".to_owned()))
        );
    }

    #[test]
    fn bench_runs_the_workloads_in_release_mode_with_the_options_given() {
        let workspace = Workspace::new();
        let args = |options: &BenchOptions| -> Vec<String> {
            bench_command(&workspace, options)
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };
        let base = [
            "run",
            "--release",
            "--offline",
            "--locked",
            "-p",
            "softshell-bench",
            "--bin",
            "softshell-bench",
            "--",
        ];
        assert_eq!(args(&BenchOptions::default()), base);
        let options = BenchOptions {
            filter: Some("-odd".to_owned()),
            check: true,
        };
        let mut expected: Vec<String> = base.iter().map(|&arg| arg.to_owned()).collect();
        expected.extend(["--check".to_owned(), "--".to_owned(), "-odd".to_owned()]);
        assert_eq!(args(&options), expected);
    }

    #[test]
    fn crash_builds_the_workload_in_release_mode() {
        let args: Vec<String> = crash::build_command(&Workspace::new())
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "build",
                "--release",
                "--offline",
                "--locked",
                "-p",
                "softshell-bench",
                "--bin",
                "crash-workload",
                "--message-format=json-render-diagnostics"
            ]
        );
    }

    #[test]
    fn fuzz_smoke_runs_the_fuzzer_in_release_mode_with_the_options_given() {
        let workspace = Workspace::new();
        let args = |options: &FuzzOptions| -> Vec<String> {
            fuzz_command(&workspace, options)
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect()
        };
        let base = [
            "run",
            "--release",
            "--offline",
            "--locked",
            "-p",
            "softshell-fuzz",
            "--",
        ];
        assert_eq!(args(&FuzzOptions::default()), base);
        let options = FuzzOptions {
            target: Some("-odd".to_owned()),
            secs: Some(0),
            seed: Some(u64::MAX),
        };
        let mut expected: Vec<String> = base.iter().map(|&arg| arg.to_owned()).collect();
        expected.extend([
            "--target=-odd".to_owned(),
            "--secs=0".to_owned(),
            "--seed=18446744073709551615".to_owned(),
        ]);
        assert_eq!(args(&options), expected);
    }

    #[test]
    fn ci_runs_every_step_even_after_failures() {
        let mut ran = Vec::new();
        let failed = failed_steps(&Step::ALL, |step| {
            ran.push(step);
            !matches!(step, Step::Deps | Step::Clippy)
        });
        assert_eq!(ran, Step::ALL);
        assert_eq!(failed, ["deps", "clippy"]);
    }

    #[test]
    fn the_steps_are_the_nine_the_spec_names_in_its_order() {
        let names: Vec<_> = Step::ALL.iter().map(|s| s.name()).collect();
        assert_eq!(
            names,
            [
                "deps", "layers", "headers", "unsafe", "features", "fmt", "clippy", "doc", "test"
            ]
        );
    }

    #[test]
    fn the_cargo_steps_are_the_gate_the_docs_name() {
        assert_eq!(FMT.args, ["fmt", "--all", "--check"]);
        assert_eq!(
            CLIPPY.args,
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--offline",
                "--locked",
                "--",
                "-D",
                "warnings"
            ]
        );
        assert_eq!(
            DOC.args,
            ["doc", "--workspace", "--no-deps", "--offline", "--locked"]
        );
        assert_eq!(DOC.env, [("RUSTDOCFLAGS", "-D warnings")]);
        assert_eq!(TEST.args, ["test", "--workspace", "--offline", "--locked"]);
        assert_eq!(
            TEST_DEV.args,
            [
                "test",
                "--workspace",
                "--features",
                "dev",
                "--offline",
                "--locked"
            ]
        );
        assert!(TEST.env.is_empty() && TEST_DEV.env.is_empty());
        assert_eq!(
            CLIPPY_DEV.args,
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--features",
                "dev",
                "--offline",
                "--locked",
                "--",
                "-D",
                "warnings"
            ]
        );
        assert!(CLIPPY.env.is_empty() && CLIPPY_DEV.env.is_empty());
        assert_eq!(
            DOC_DEV.args,
            [
                "doc",
                "--workspace",
                "--no-deps",
                "--features",
                "dev",
                "--offline",
                "--locked"
            ]
        );
        assert_eq!(DOC_DEV.env, [("RUSTDOCFLAGS", "-D warnings")]);
        assert_eq!(
            CLIPPYS.map(|step| step.args),
            [CLIPPY.args, CLIPPY_DEV.args]
        );
        assert_eq!(DOCS.map(|step| step.args), [DOC.args, DOC_DEV.args]);
        assert_eq!(TESTS.map(|step| step.args), [TEST.args, TEST_DEV.args]);
    }

    #[test]
    fn the_dev_commands_run_only_when_a_member_declares_dev() {
        for steps in [&CLIPPYS, &DOCS, &TESTS] {
            dev_commands_run_only_when_a_member_declares_dev(steps);
        }
    }

    /// Checks that [`dev_steps`] picks both of `steps` only for a
    /// workspace with a member that declares `dev`.
    fn dev_commands_run_only_when_a_member_declares_dev(steps: &'static [&'static CargoStep; 2]) {
        use crate::metadata::tests::{metadata, package};
        let [plain_step, dev_step] = *steps;
        let (only, then) = ([plain_step.args], [plain_step.args, dev_step.args]);
        let args =
            |m: &Metadata| -> Vec<_> { dev_steps(m, steps).iter().map(|s| s.args).collect() };
        let plain = package("a", "crates/a", None, &[]);
        let with = |features: &str| {
            package("d", "crates/d", None, &[])
                .replace(r#""features": {}"#, &format!(r#""features": {features}"#))
        };
        let dev = with(r#"{"dev": []}"#);
        let both = ["a-id", "d-id"];
        assert_eq!(
            args(&metadata(std::slice::from_ref(&plain), &["a-id"])),
            only
        );
        assert_eq!(args(&metadata(&[plain.clone(), dev.clone()], &both)), then);
        // Only a feature named exactly `dev` counts, and only a member's.
        let near = with(r#"{"devx": [], "x": ["dev"]}"#);
        assert_eq!(args(&metadata(&[plain.clone(), near], &both)), only);
        assert_eq!(args(&metadata(&[plain, dev], &["a-id"])), only);
    }

    #[test]
    fn cargo_steps_runs_every_command_even_after_one_fails() {
        let mut ran = Vec::new();
        let findings = cargo_steps(&TESTS, |step| {
            ran.push(step.args);
            Ok(vec![Finding::new("", step.args.join(" "))])
        })
        .unwrap();
        assert_eq!(ran, [TEST.args, TEST_DEV.args]);
        let messages: Vec<_> = findings.iter().map(|f| f.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "test --workspace --offline --locked",
                "test --workspace --features dev --offline --locked"
            ]
        );
    }

    #[test]
    fn cargo_steps_passes_when_every_command_passes() {
        let findings = cargo_steps(&TESTS, |_| Ok(Vec::new())).unwrap();
        assert!(findings.is_empty());
    }

    #[test]
    fn cargo_steps_stops_at_an_error() {
        let mut ran = 0;
        let result = cargo_steps(&TESTS, |_| {
            ran += 1;
            Err(XtaskError::Io {
                doing: "running cargo".to_owned(),
                source: std::io::Error::from(std::io::ErrorKind::NotFound),
            })
        });
        assert!(matches!(result, Err(XtaskError::Io { .. })), "{result:?}");
        assert_eq!(ran, 1);
    }

    /// The value `command` sets for the environment variable `key`.
    fn env<'a>(command: &'a Command, key: &str) -> Option<&'a std::ffi::OsStr> {
        command
            .get_envs()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v)
    }

    #[test]
    fn every_cargo_call_is_offline() {
        let workspace = Workspace::new();
        let mut commands: Vec<Command> =
            [&FMT, &CLIPPY, &DOC, &TEST, &TEST_DEV, &CLIPPY_DEV, &DOC_DEV]
                .into_iter()
                .map(|step| cargo_command(&workspace, step))
                .collect();
        commands.push(Metadata::command(&workspace));
        commands.push(fuzz_command(&workspace, &FuzzOptions::default()));
        commands.push(crash::build_command(&workspace));
        commands.push(crash::exhaustive_command(&workspace, Some(1)));
        commands.push(bench_command(
            &workspace,
            &BenchOptions {
                filter: Some("x".to_owned()),
                check: true,
            },
        ));
        assert_eq!(commands.len(), 12);
        for command in &commands {
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(
                env(command, "CARGO_NET_OFFLINE"),
                Some("true".as_ref()),
                "{args:?}"
            );
            assert_eq!(command.get_current_dir(), Some(workspace.root()));
            // `cargo fmt` takes neither flag, and resolves nothing.
            if args.first() != Some(&"fmt".as_ref()) {
                assert!(args.contains(&"--offline".as_ref()), "{args:?}");
                assert!(args.contains(&"--locked".as_ref()), "{args:?}");
            }
        }
        for doc in [&commands[2], &commands[6]] {
            assert_eq!(env(doc, "RUSTDOCFLAGS"), Some("-D warnings".as_ref()));
        }
    }

    #[test]
    fn usage_names_every_command() {
        for step in Step::ALL {
            assert!(
                USAGE.contains(&format!("\n  {} ", step.name())),
                "{}",
                step.name()
            );
        }
        assert!(USAGE.contains("\n  ci "));
        assert!(USAGE.contains("\n  fuzz-smoke "));
        assert!(USAGE.contains("\n  crash [--minutes <n>] [--seed <s>] [--ack-early]\n"));
        assert!(USAGE.contains("\n  crash --exhaustive [--seed <s>]\n"));
        assert!(USAGE.contains("\n  bench [<filter>] [--check]\n"));
        assert!(USAGE.contains("\n  help "));
    }
}
