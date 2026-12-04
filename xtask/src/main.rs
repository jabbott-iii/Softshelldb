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
//! checks of `cargo xtask ci`, and each one alone.
//!
//! Its design is in "`xtask`" in `docs/subsystems/cli-and-tools.md`, and
//! the checks are listed in "Guardrail checks" in `docs/04-quality.md`.
//! Roadmap tasks M0.7, M3.8, M4.5, and M8.2 will add the fuzz smoke, crash,
//! benchmark, and soak commands. It never uploads, publishes, reads a
//! secret, or reaches the network: every cargo command it runs is offline.
//!
//! Exit status: 0 when every check passed, 1 when a check found a problem
//! or could not run, 2 for a command line it does not understand.

mod check;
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
use crate::error::XtaskError;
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
  clippy    cargo clippy, warnings as errors
  doc       cargo doc, warnings as errors
  test      cargo test --workspace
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
            Self::Clippy => cargo_step(workspace, &CLIPPY),
            Self::Doc => cargo_step(workspace, &DOC),
            Self::Test => cargo_step(workspace, &TEST),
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

/// `clippy`.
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

/// `doc`: warnings, such as a broken intra-doc link, are errors.
const DOC: CargoStep = CargoStep {
    args: &["doc", "--workspace", "--no-deps", "--offline", "--locked"],
    env: &[("RUSTDOCFLAGS", "-D warnings")],
};

/// `test`.
const TEST: CargoStep = CargoStep {
    args: &["test", "--workspace", "--offline", "--locked"],
    env: &[],
};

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
        let mut commands: Vec<Command> = [&FMT, &CLIPPY, &DOC, &TEST]
            .into_iter()
            .map(|step| cargo_command(&workspace, step))
            .collect();
        commands.push(Metadata::command(&workspace));
        assert_eq!(commands.len(), 5);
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
        assert_eq!(
            env(&commands[2], "RUSTDOCFLAGS"),
            Some("-D warnings".as_ref())
        );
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
        assert!(USAGE.contains("\n  help "));
    }
}
