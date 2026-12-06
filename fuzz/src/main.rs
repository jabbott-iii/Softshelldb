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

//! `softshell-fuzz`, softshellDB's own fuzzer: it feeds each decoder's
//! target its seeds, then mutated seeds, and saves every input that
//! panics, hangs, or gets a wrong answer. `cargo xtask fuzz-smoke` runs it
//! in release mode.
//!
//! Its design is in "The fuzzer" in `docs/subsystems/cli-and-tools.md`.
//! The `targets` module lists the targets, `mutate` makes the inputs, and
//! `driver` runs them. Seeds are in `fuzz/corpus/<target>/`, and findings
//! go to `fuzz/crashes/<target>/`, which Git ignores. Each decoder's
//! roadmap task adds its target.
//!
//! Exit status: 0 when no input made a finding, 1 when one did or the run
//! could not go on, 2 for a command line it does not understand.

// Printing is this binary's job ("Workspace layout" in `docs/01-architecture.md`).
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod driver;
mod mutate;
mod targets;

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use softshell_core::cli::{Args, CliError};
use softshell_core::clock::{Clock, SystemClock};
use softshell_core::error::Chain;

use crate::driver::{Config, HANG_AFTER};
use crate::targets::{TARGETS, Target};

/// How long each target runs mutated inputs when `--secs` isn't given.
const DEFAULT_SECS: u64 = 60;

const USAGE: &str = "\
usage: softshell-fuzz [--target <t>] [--secs <n>] [--seed <s>]

Runs each target, or only <t>: first every seed in fuzz/corpus/<t>/, then
mutated seeds for <n> seconds (default 60; 0 runs the seeds alone), with
mutations drawn from seed <s> (default: from the clock). The first line
for each target names the seed, so `--seed` replays the run. Each input
that panics, runs for over 2 s, or gets a wrong answer is saved in
fuzz/crashes/<t>/, and a hang ends the run.

Exit status: 0 when nothing was found, 1 when something was or the run
could not go on, 2 for a command line not understood.

targets:";

/// The usage text, with the list of targets.
fn usage() -> String {
    let mut text = USAGE.to_owned();
    // The descriptions line up after the longest name.
    let width = TARGETS
        .iter()
        .map(|target| target.name.len())
        .max()
        .unwrap_or(0);
    for target in &TARGETS {
        // Writing to a `String` can't fail.
        let _ = write!(text, "\n  {:<width$} {}", target.name, target.about);
    }
    text
}

/// What the command line asks for.
#[derive(Debug)]
enum Request {
    Help,
    Fuzz(Options),
}

/// The options of a run.
#[derive(Debug)]
struct Options {
    /// The targets to run, in order.
    targets: &'static [Target],
    /// `--secs`: how long each target runs mutated inputs.
    secs: u64,
    /// `--seed`, if given.
    seed: Option<u64>,
}

fn parse(mut args: Args) -> Result<Request, CliError> {
    // `--help` or `-h` anywhere asks for the usage.
    if args.flag("--help")? || args.flag("-h")? {
        return Ok(Request::Help);
    }
    let target: Option<String> = args.value("--target")?;
    let secs = args.value("--secs")?.unwrap_or(DEFAULT_SECS);
    let seed = args.value("--seed")?;
    args.positionals()?.finish()?;
    let targets = match target {
        None => &TARGETS[..],
        Some(name) => match targets::find(&name) {
            Some(target) => std::slice::from_ref(target),
            None => {
                let names: Vec<&str> = TARGETS.iter().map(|t| t.name).collect();
                return Err(CliError::InvalidValue {
                    option: "--target".to_owned(),
                    value: name,
                    reason: format!("no such target; the targets are {}", names.join(", ")),
                });
            }
        },
    };
    Ok(Request::Fuzz(Options {
        targets,
        secs,
        seed,
    }))
}

/// The fuzzer's folder, which holds `corpus/` and `crashes/`: the
/// `CARGO_MANIFEST_DIR` that `cargo run` sets, or the one this binary was
/// built in when it is run directly.
fn fuzz_dir() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
}

/// A seed for a run without `--seed`: the time in nanoseconds, which the
/// run prints so it can be replayed.
fn clock_seed() -> u64 {
    SystemClock.now().as_nanos().cast_unsigned()
}

fn main() -> ExitCode {
    let options = match parse(Args::from_env()) {
        Ok(Request::Fuzz(options)) => options,
        Ok(Request::Help) => {
            return if writeln!(std::io::stdout(), "{}", usage()).is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        Err(err) => {
            eprintln!("error: {err}\n\n{}", usage());
            return ExitCode::from(2);
        }
    };
    let config = Config {
        dir: fuzz_dir(),
        budget: Duration::from_secs(options.secs),
        seed: options.seed.unwrap_or_else(clock_seed),
        hang_after: HANG_AFTER,
    };
    let result = driver::run(&config, options.targets, &mut std::io::stdout().lock());
    match result {
        Ok(findings) if findings.is_empty() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("error: {}", Chain::new(&err));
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

    /// The target names, seconds, and seed of a parsed run.
    fn run_of(args: &[&str]) -> (Vec<&'static str>, u64, Option<u64>) {
        match parsed(args) {
            Ok(Request::Fuzz(options)) => (
                options.targets.iter().map(|t| t.name).collect(),
                options.secs,
                options.seed,
            ),
            other => panic!("{args:?} gave {other:?}"),
        }
    }

    #[test]
    fn options_default_to_every_target_for_60_seconds() {
        assert_eq!(
            run_of(&[]),
            (
                vec![
                    "json",
                    "jsonc",
                    "sdoc",
                    "keycode",
                    "slz",
                    "framing",
                    "wal_segment",
                    "wal_batch",
                    "sst_block",
                    "sst_footer",
                    "sst_file",
                    "manifest",
                    "current_file",
                    "identity_file"
                ],
                60,
                None
            )
        );
    }

    #[test]
    fn options_pick_the_target_seconds_and_seed() {
        assert_eq!(
            run_of(&[
                "--target",
                "jsonc",
                "--secs",
                "0",
                "--seed=18446744073709551615"
            ]),
            (vec!["jsonc"], 0, Some(u64::MAX))
        );
    }

    #[test]
    fn help_wins_over_everything_else() {
        assert!(matches!(
            parsed(&["--target", "nope", "--help"]),
            Ok(Request::Help)
        ));
        assert!(matches!(parsed(&["-h"]), Ok(Request::Help)));
    }

    #[test]
    fn command_lines_it_does_not_understand() {
        assert_eq!(
            parsed(&["--target", "nope"]).unwrap_err(),
            CliError::InvalidValue {
                option: "--target".to_owned(),
                value: "nope".to_owned(),
                reason: "no such target; the targets are json, jsonc, sdoc, keycode, slz, framing, wal_segment, wal_batch, sst_block, sst_footer, sst_file, manifest, current_file, identity_file"
                    .to_owned(),
            }
        );
        assert!(matches!(
            parsed(&["--secs", "ten"]),
            Err(CliError::InvalidValue { option, .. }) if option == "--secs"
        ));
        assert!(matches!(
            parsed(&["--seed", "-1"]),
            Err(CliError::InvalidValue { option, .. }) if option == "--seed"
        ));
        assert_eq!(
            parsed(&["--secs"]).unwrap_err(),
            CliError::MissingValue("--secs".to_owned())
        );
        assert_eq!(
            parsed(&["--fast"]).unwrap_err(),
            CliError::UnknownOption("--fast".to_owned())
        );
        assert_eq!(
            parsed(&["json"]).unwrap_err(),
            CliError::UnexpectedArgument("json".to_owned())
        );
    }

    #[test]
    fn usage_lists_every_target() {
        let text = usage();
        assert!(text.ends_with(
            "targets:\n  json          JSON text, `softshell_codec::json::parse`\n  jsonc         JSONC text, `softshell_codec::jsonc::parse`\n  sdoc          SDOC documents, `softshell_codec::sdoc::decode` and `field`\n  keycode       keycode keys, `softshell_codec::keycode::decode`\n  slz           SLZ streams, `softshell_codec::slz::decompress`\n  framing       framed log files, `softshell_codec::framing::Reader`\n  wal_segment   WAL segments, `softshell_storage::wal::Replayer::read_segment`\n  wal_batch     WAL batch records, `softshell_storage::batch::WriteBatch::decode`\n  sst_block     SST blocks, `softshell_storage::sst::Block::decode` and `BlockCursor`\n  sst_footer    SST footers and block handles, `softshell_storage::sst::Footer::decode`\n  sst_file      SST files, `softshell_storage::sst::Table::open`, `get`, and `range`\n  manifest      manifests, `softshell_storage::manifest::replay`\n  current_file  `CURRENT` files, `softshell_storage::manifest::decode_current`\n  identity_file `IDENTITY` files, `softshell_storage::manifest::decode_identity`"
        ), "{text}");
    }
}
