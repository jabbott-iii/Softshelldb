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

//! `cargo xtask` run the way people run it: the built binary, pointed at a
//! fixture workspace in `tests/fixtures/`. Each fixture plants one kind of
//! problem beside files that pass, and each test checks the exact output,
//! so a check that finds nothing, or names the wrong file, fails.
//!
//! The workspace's own source checks skip `xtask/tests/fixtures/`, so the
//! planted problems are not the workspace's.

use std::path::{Path, PathBuf};
use std::process::Command;

/// What one run printed, and how it exited.
#[derive(Debug, PartialEq, Eq)]
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// The fixture workspace `name`.
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// Runs `xtask <command>` on the fixture `name`, as `cargo xtask` would run
/// it there: `CARGO_MANIFEST_DIR` names the fixture's `xtask` folder, whose
/// parent is the workspace to check. Cargo builds into a directory of these
/// tests' own, so a fixture never gains a `target/`.
fn xtask(name: &str, command: &str) -> Run {
    let root = fixture(name);
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg(command)
        .current_dir(&root)
        .env("CARGO_MANIFEST_DIR", root.join("xtask"))
        .env(
            "CARGO_TARGET_DIR",
            Path::new(env!("CARGO_TARGET_TMPDIR")).join("xtask-fixtures"),
        )
        .output()
        .expect("the xtask binary that cargo built for these tests starts");
    Run {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).expect("xtask prints UTF-8"),
        stderr: String::from_utf8(output.stderr).expect("xtask prints UTF-8"),
    }
}

/// The run of a check that found problems: status 1, exactly `stdout`, and
/// nothing on stderr.
fn failed(stdout: &str) -> Run {
    Run {
        code: Some(1),
        stdout: stdout.to_owned(),
        stderr: String::new(),
    }
}

#[test]
fn deps_names_the_manifest_of_a_crate_from_crates_io() {
    assert_eq!(
        xtask("deps-registry", "deps"),
        failed(
            "\
== deps
crates/a/Cargo.toml: [dependencies]: `serde` comes from crates.io and is not an approved crate from crates.io in xtask/deps-allowlist.txt; a third-party crate needs the user's approval (docs/02-dependency-policy.md)
1 problem
"
        )
    );
}

#[test]
fn layers_names_the_manifest_of_a_forbidden_edge() {
    assert_eq!(
        xtask("layers-forbidden-edge", "layers"),
        failed(
            "\
== layers
crates/txn/Cargo.toml: `fixture-txn` may not depend on `fixture-codec` (in [dependencies]); its row of the dependency matrix allows only `core` (ADR-0005)
1 problem
"
        )
    );
}

#[test]
fn headers_names_a_file_without_the_license_header() {
    assert_eq!(
        xtask("headers-missing", "headers"),
        failed(
            "\
== headers
crates/a/src/missing.rs:1: has no license header; it must start with `// Copyright 2026 Joseph Anthony Abbott III` (ADR-0004)
1 problem
"
        )
    );
}

#[test]
fn unsafe_names_a_crate_root_that_does_not_forbid_unsafe_code() {
    assert_eq!(
        xtask("unsafe-no-forbid", "unsafe"),
        failed(
            "\
== unsafe
crates/omits/src/lib.rs: is a crate root without `#![forbid(unsafe_code)]`, which every crate root has, so that the rule holds even without the workspace's lints (ADR-0003)
1 problem
"
        )
    );
}

#[test]
fn unsafe_names_the_line_of_unsafe_code_in_a_doc_example() {
    // The word in the example's string and comment is not code.
    assert_eq!(
        xtask("unsafe-doc-example", "unsafe"),
        failed(
            "\
== unsafe
crates/a/src/lib.rs:8: `unsafe` in a doc example, which `cargo test` compiles and runs (ADR-0003)
1 problem
"
        )
    );
}

#[test]
fn features_names_a_ticked_task_outside_every_feature() {
    assert_eq!(
        xtask("features-unlisted-task", "features"),
        failed(
            "\
== features
docs/features.jsonc: ticked task M0.2 belongs to no feature
1 problem
"
        )
    );
}

#[test]
fn ci_runs_all_nine_checks_and_names_each_that_failed() {
    let run = xtask("ci-every-check", "ci");
    assert_eq!(run.code, Some(1), "{run:#?}");
    // The five source checks each find their planted problem, and the four
    // cargo checks still run after them and pass.
    let checks = format!(
        "\
== ci: checking {}
== deps
.cargo/config.toml:1: `term` is not allowed: .cargo/config.toml holds only the `xtask` alias, so that it cannot change where cargo gets code or how it builds (docs/02-dependency-policy.md)
.cargo/config.toml:2: `term.quiet` is not allowed: .cargo/config.toml holds only the `xtask` alias, so that it cannot change where cargo gets code or how it builds (docs/02-dependency-policy.md)
2 problems
== layers
crates/a/Cargo.toml: `fixture-a` is in `crates/a`, but its row of the dependency matrix says `crates/alpha`
1 problem
== headers
crates/a/src/lib.rs:1: has no license header; it must start with `// Copyright 2026 Joseph Anthony Abbott III` (ADR-0004)
1 problem
== unsafe
crates/a/src/lib.rs: is a crate root without `#![forbid(unsafe_code)]`, which every crate root has, so that the rule holds even without the workspace's lints (ADR-0003)
1 problem
== features
docs/features.jsonc: `Skeleton`: `ticked` does not match the roadmap; the roadmap ticks M0.1 (rewrite the summary for what is built, then update `ticked`)
1 problem
== fmt
ok
== clippy
ok
== doc
ok
== test
",
        fixture("ci-every-check").display()
    );
    // Between `== test` and its `ok` is the output of `cargo test` itself,
    // which holds timings.
    let ending = "\
ok
== ci: 5 of 9 checks failed: deps, layers, headers, unsafe, features
";
    assert!(
        run.stdout.starts_with(&checks) && run.stdout.ends_with(ending),
        "expected\n{checks}…\n{ending}\ngot\n{}",
        run.stdout
    );
}

#[test]
fn an_unknown_command_exits_with_status_2_and_the_usage() {
    let help = xtask("ci-every-check", "help");
    assert_eq!((help.code, help.stderr.as_str()), (Some(0), ""));
    assert!(help.stdout.starts_with("usage: cargo xtask <command>\n"));
    // The pre-reset name of `cargo xtask unsafe` is gone.
    assert_eq!(
        xtask("ci-every-check", "unsafe-audit"),
        Run {
            code: Some(2),
            stdout: String::new(),
            stderr: format!("error: unknown command `unsafe-audit`\n\n{}\n", help.stdout),
        }
    );
}
