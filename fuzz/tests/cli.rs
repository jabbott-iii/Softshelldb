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

//! `softshell-fuzz` run the way `cargo xtask fuzz-smoke` runs it: the built
//! binary, with `CARGO_MANIFEST_DIR` naming its folder. Each test gives it
//! a `fuzz` folder of its own, holding copies of the real seeds, so a run
//! never writes into the workspace.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// What one run printed, and how it exited.
#[derive(Debug)]
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// A fresh `fuzz` folder for the test `name`, with copies of the
/// workspace's seeds for each of `targets`.
fn scratch(name: &str, targets: &[&str]) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("fuzz-cli")
        .join(name)
        .join("fuzz");
    if dir.exists() {
        fs::remove_dir_all(&dir).expect("an earlier run's folder can be removed");
    }
    let real = Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus");
    for target in targets {
        let corpus = dir.join("corpus").join(target);
        fs::create_dir_all(&corpus).expect("the test's corpus folder can be made");
        for entry in
            fs::read_dir(real.join(target)).expect("the workspace has seeds for each target")
        {
            let entry = entry.expect("the seed folder can be listed");
            fs::copy(entry.path(), corpus.join(entry.file_name())).expect("a seed can be copied");
        }
    }
    dir
}

/// The number of seeds the workspace has for `target`.
fn seed_count(target: &str) -> usize {
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("corpus")
        .join(target);
    fs::read_dir(corpus)
        .expect("the workspace has seeds for each target")
        .count()
}

fn fuzz(dir: &Path, args: &[&str]) -> Run {
    let output = Command::new(env!("CARGO_BIN_EXE_softshell-fuzz"))
        .args(args)
        .env("CARGO_MANIFEST_DIR", dir)
        .output()
        .expect("the softshell-fuzz binary that cargo built for these tests starts");
    Run {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).expect("softshell-fuzz prints UTF-8"),
        stderr: String::from_utf8(output.stderr).expect("softshell-fuzz prints UTF-8"),
    }
}

/// The run's lines for a target that found nothing: its first line, and
/// its last line up to the time, which varies.
fn clean_target(lines: &[&str], target: &str, secs: u64, seed: u64) -> (String, String) {
    let first = format!(
        "fuzz: {target}: seeds: {}; mutations: {secs} s from --seed {seed}",
        seed_count(target)
    );
    let i = lines
        .iter()
        .position(|line| *line == first)
        .unwrap_or_else(|| panic!("no `{first}` in {lines:?}"));
    let done = lines[i + 1];
    assert!(done.ends_with(" s; no findings"), "{done}");
    (
        lines[i].to_owned(),
        done.split(" in ").next().unwrap_or_default().to_owned(),
    )
}

#[test]
fn the_seeds_alone_pass_every_target_and_leave_no_files() {
    let targets = [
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
        "identity_file",
    ];
    let dir = scratch("seeds", &targets);
    let run = fuzz(&dir, &["--secs", "0", "--seed", "5"]);
    assert_eq!(
        (run.code, run.stderr.as_str()),
        (Some(0), ""),
        "{}",
        run.stdout
    );
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(lines.len(), 29, "{lines:?}");
    for target in targets {
        let (_, done) = clean_target(&lines, target, 0, 5);
        assert_eq!(
            done,
            format!("fuzz: {target}: inputs: {}", seed_count(target))
        );
        let crashes = dir.join("crashes").join(target);
        assert_eq!(fs::read_dir(crashes).unwrap().count(), 0);
    }
    assert_eq!(lines[28], "fuzz: no findings");
}

#[test]
fn mutations_run_for_the_seconds_given() {
    let dir = scratch("mutations", &["json"]);
    let run = fuzz(&dir, &["--target", "json", "--secs", "1", "--seed", "9"]);
    assert_eq!(
        (run.code, run.stderr.as_str()),
        (Some(0), ""),
        "{}",
        run.stdout
    );
    let lines: Vec<&str> = run.stdout.lines().collect();
    let (_, done) = clean_target(&lines, "json", 1, 9);
    let inputs: usize = done.rsplit(' ').next().unwrap().parse().unwrap();
    assert!(inputs > seed_count("json"), "{done}");
    assert_eq!(lines.last(), Some(&"fuzz: no findings"));
}

#[test]
fn an_unknown_target_is_a_command_line_error() {
    let dir = scratch("unknown", &[]);
    let run = fuzz(&dir, &["--target", "xml"]);
    assert_eq!((run.code, run.stdout.as_str()), (Some(2), ""));
    assert!(
        run.stderr.starts_with(
            "error: invalid value `xml` for `--target`: no such target; the targets are json, jsonc, sdoc, keycode, slz, framing, wal_segment, wal_batch, sst_block, sst_footer, sst_file, manifest, current_file, identity_file\n\nusage: softshell-fuzz "
        ),
        "{}",
        run.stderr
    );
}

#[test]
fn help_prints_the_usage_and_the_targets() {
    let dir = scratch("help", &[]);
    let run = fuzz(&dir, &["--help"]);
    assert_eq!((run.code, run.stderr.as_str()), (Some(0), ""));
    assert!(
        run.stdout
            .starts_with("usage: softshell-fuzz [--target <t>] [--secs <n>] [--seed <s>]\n")
    );
    assert!(
        run.stdout.contains("\n  json          JSON"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  jsonc         JSONC"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  sdoc          SDOC"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  keycode       keycode"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  slz           SLZ"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  framing       framed"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  wal_segment   WAL segments"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  wal_batch     WAL batch"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  sst_block     SST blocks"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  sst_footer    SST footers"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  sst_file      SST files"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  manifest      manifests"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  current_file  `CURRENT` files"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("\n  identity_file `IDENTITY` files"),
        "{}",
        run.stdout
    );
}

#[test]
fn a_missing_corpus_ends_the_run_with_status_1() {
    let dir = scratch("missing", &[]);
    let run = fuzz(&dir, &["--target", "jsonc", "--secs", "0"]);
    assert_eq!((run.code, run.stdout.as_str()), (Some(1), ""));
    let corpus = dir.join("corpus").join("jsonc");
    let expected = format!("error: reading the seeds in {}: ", corpus.display());
    assert!(run.stderr.starts_with(&expected), "{}", run.stderr);
}
