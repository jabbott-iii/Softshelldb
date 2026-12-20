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

//! `softshell-bench`, the benchmark workloads that measure each performance
//! budget in `docs/00-overview.md`, run through `cargo xtask bench`. Its
//! package also holds `crash-workload`, the program that crash runs kill.
//!
//! Each workload warms up, then runs 10 times on the real file system, in
//! a scratch directory under `<target>/bench/work/`. The results print as a
//! table and go to `<target>/bench/<workload>.json` with the machine's
//! description, where `<target>` is cargo's target directory. With
//! `--check`, on the reference machine only, each budget's limits are
//! checked against the results.
//!
//! Its design is in "Benchmarks" and "Crash runs" in
//! `docs/subsystems/cli-and-tools.md`. Roadmap task M4.5 built the harness
//! and the storage workloads; M5.3, M6.5, M7.2, and M8.2 will add theirs.
//!
//! Exit status: 0 when every workload ran and every budget checked passed,
//! 1 when a workload failed, a budget was missed, `--check` ran off the
//! reference machine, or this target has no `OsVfs` (on macOS and Windows
//! until roadmap tasks M1.3 and M1.4 build it there), and 2 for a command
//! line it does not understand.

// Printing is this binary's job ("Workspace layout" in `docs/01-architecture.md`).
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod budgets;
mod data;
mod error;
mod harness;
mod machine;
mod workloads;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use softshell_codec::json;
use softshell_codec::value::{Object, Value};
use softshell_core::cli::{Args, CliError};
use softshell_core::error::Chain;
use softshell_platform::vfs::Vfs;

use crate::budgets::{BUDGETS, byte_rate, duration, number};
use crate::error::BenchError;
use crate::harness::{RUNS, Run, Summary, Workload, measure, per_sec, percentile};

const USAGE: &str = "\
usage: softshell-bench [--check] [--] [<filter>]

Runs every workload whose name contains <filter>, or every workload:
a warm-up run, then 10 timed runs each. Prints a table and writes
<target>/bench/<workload>.json.

--check   on the reference machine, also checks each budget of
          docs/00-overview.md that the workloads run measure

Exit status: 0 when every workload ran and every budget checked passed,
1 when a workload failed, a budget was missed, or --check ran off the
reference machine, 2 for a command line not understood.
";

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Help,
    Run { filter: Option<String>, check: bool },
}

fn parse(mut args: Args) -> Result<Request, CliError> {
    if args.flag("--help")? || args.flag("-h")? {
        return Ok(Request::Help);
    }
    let check = args.flag("--check")?;
    let mut positionals = args.positionals()?;
    let filter = positionals.optional("filter")?;
    positionals.finish()?;
    Ok(Request::Run { filter, check })
}

/// The workloads of `all` whose names contain `filter`, in order.
fn select(all: Vec<Box<dyn Workload>>, filter: Option<&str>) -> Vec<Box<dyn Workload>> {
    all.into_iter()
        .filter(|workload| filter.is_none_or(|f| workload.name().contains(f)))
        .collect()
}

/// Cargo's target directory: two levels above this program, which cargo
/// builds into `<target>/release/`.
fn target_dir() -> Result<PathBuf, BenchError> {
    let exe = std::env::current_exe().map_err(BenchError::io("finding this program"))?;
    exe.parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or(BenchError::Broken("this program has no target directory"))
}

/// `value` as JSON: a number, or `null` for `None` and for a value JSON
/// can't hold, such as NaN.
fn number_value(value: Option<f64>) -> Value {
    value
        .filter(|v| v.is_finite())
        .map_or(Value::Null, Value::Float)
}

/// The summary's latencies and rates, as `summary` and `run` both report
/// them, into `object`.
fn insert_numbers(object: &mut Object, numbers: [(&str, Option<f64>); 7]) {
    for (name, value) in numbers {
        object.insert(name, number_value(value));
    }
}

/// The results file of `summary`: the machine, then the summary, then
/// each run.
fn results_json(summary: &Summary, machine: &[(&'static str, String)]) -> String {
    let mut root = Object::new();
    root.insert("workload", summary.workload);
    let mut described = Object::new();
    for (name, value) in machine {
        described.insert(*name, value.as_str());
    }
    root.insert("machine", Value::Object(described));
    root.insert("runs", i64::from(RUNS));
    insert_numbers(
        &mut root,
        [
            ("p50_ns", summary.p50),
            ("p95_ns", summary.p95),
            ("p99_ns", summary.p99),
            ("ops_per_sec", summary.ops_per_sec),
            ("bytes_per_sec", summary.bytes_per_sec),
            ("write_amplification", summary.write_amp),
            ("space_amplification", summary.space_amp),
        ],
    );
    let mut extra = Object::new();
    for &(name, value) in &summary.extra {
        extra.insert(name, number_value(Some(value)));
    }
    root.insert("extra", Value::Object(extra));
    let each: Vec<Value> = summary.runs.iter().map(run_json).collect();
    root.insert("each_run", Value::Array(each));
    let mut text = json::to_string_pretty(&Value::Object(root));
    text.push('\n');
    text
}

/// One run, for the results file.
fn run_json(run: &Run) -> Value {
    let mut sorted = run.latencies.clone();
    sorted.sort_unstable();
    // `as` is exact for latencies below 2^53 ns.
    let latency = |p| percentile(&sorted, p).map(|ns| ns as f64);
    let mut object = Object::new();
    object.insert("ops", i64::try_from(run.ops).unwrap_or(i64::MAX));
    object.insert("bytes", i64::try_from(run.bytes).unwrap_or(i64::MAX));
    object.insert(
        "elapsed_ns",
        i64::try_from(run.elapsed.as_nanos()).unwrap_or(i64::MAX),
    );
    insert_numbers(
        &mut object,
        [
            ("p50_ns", latency(50)),
            ("p95_ns", latency(95)),
            ("p99_ns", latency(99)),
            (
                "ops_per_sec",
                (run.ops > 0).then(|| per_sec(run.ops, run.elapsed)),
            ),
            (
                "bytes_per_sec",
                (run.bytes > 0).then(|| per_sec(run.bytes, run.elapsed)),
            ),
            ("write_amplification", run.write_amp),
            ("space_amplification", run.space_amp),
        ],
    );
    let mut extra = Object::new();
    for &(name, value) in &run.extra {
        extra.insert(name, number_value(Some(value)));
    }
    object.insert("extra", Value::Object(extra));
    Value::Object(object)
}

/// `value` printed with `show`, or `-` for none.
fn cell(value: Option<f64>, show: fn(f64) -> String) -> String {
    value.map_or_else(|| "-".to_owned(), show)
}

/// A rate as the table prints it: "312,000".
fn rate(value: f64) -> String {
    number(value)
}

/// An amplification as the table prints it: "6.07×".
fn times(value: f64) -> String {
    format!("{}×", number(value))
}

/// The table of `summaries`, with each one's extra numbers on lines of
/// their own below its row.
fn table(summaries: &[Summary]) -> String {
    let mut out = format!(
        "{:<20} {:>10} {:>10} {:>10} {:>12} {:>11} {:>9} {:>9}\n",
        "workload", "p50", "p95", "p99", "ops/s", "data rate", "write amp", "space amp"
    );
    for s in summaries {
        out.push_str(&format!(
            "{:<20} {:>10} {:>10} {:>10} {:>12} {:>11} {:>9} {:>9}\n",
            s.workload,
            cell(s.p50, duration),
            cell(s.p95, duration),
            cell(s.p99, duration),
            cell(s.ops_per_sec, rate),
            cell(s.bytes_per_sec, byte_rate),
            cell(s.write_amp, times),
            cell(s.space_amp, times),
        ));
        for (name, value) in &s.extra {
            out.push_str(&format!("    {name}: {}\n", number(*value)));
        }
    }
    out
}

/// Runs `workloads` over `vfs`, printing each run as it ends and writing
/// each workload's results file into `target/bench/`.
fn run_all(
    workloads: &mut [Box<dyn Workload>],
    vfs: &Arc<dyn Vfs>,
    target: &Path,
) -> Result<Vec<Summary>, BenchError> {
    let out = target.join("bench");
    let machine = machine::describe();
    // The load average shows whether other work shared the machine, which
    // makes timings noisy.
    for (name, value) in &machine {
        println!("== machine: {name}: {value}");
    }
    let mut summaries = Vec::new();
    for workload in workloads {
        let name = workload.name();
        println!("== {name}");
        // `as` is exact for times below 2^53 ns, about 104 days.
        let mut progress = |run: u32, result: &Run| {
            let mut sorted = result.latencies.clone();
            sorted.sort_unstable();
            let p50 =
                percentile(&sorted, 50).map_or_else(|| "-".to_owned(), |ns| duration(ns as f64));
            let label = if run == 0 {
                "warm-up".to_owned()
            } else {
                format!("run {run}")
            };
            println!(
                "   {label}: p50 {p50}, {} ops/s, {}",
                number(per_sec(result.ops, result.elapsed)),
                duration(result.elapsed.as_nanos() as f64)
            );
        };
        let summary = measure(
            workload.as_mut(),
            vfs,
            &out.join("work").join(name),
            &mut progress,
        )?;
        std::fs::create_dir_all(&out)
            .map_err(BenchError::io(format!("creating {}", out.display())))?;
        let file = out.join(format!("{name}.json"));
        std::fs::write(&file, results_json(&summary, &machine))
            .map_err(BenchError::io(format!("writing {}", file.display())))?;
        summaries.push(summary);
    }
    Ok(summaries)
}

fn main() -> ExitCode {
    let (filter, check) = match parse(Args::from_env()) {
        Ok(Request::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Request::Run { filter, check }) => (filter, check),
        Err(err) => {
            eprintln!("error: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let mut workloads = select(workloads::all(), filter.as_deref());
    if workloads.is_empty() {
        let names: Vec<&str> = workloads::all().iter().map(|w| w.name()).collect();
        eprintln!(
            "error: no workload matches `{}`; the workloads are {}",
            filter.unwrap_or_default(),
            names.join(", ")
        );
        return ExitCode::from(2);
    }
    if check
        && !machine::is_reference(&std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default())
    {
        println!("bench: not the reference machine; budgets not checked");
        return ExitCode::FAILURE;
    }
    let run = harness::real_fs()
        .and_then(|vfs| target_dir().and_then(|target| run_all(&mut workloads, &vfs, &target)));
    let summaries = match run {
        Ok(summaries) => summaries,
        Err(err) => {
            println!("error: {}", Chain::new(&err));
            return ExitCode::FAILURE;
        }
    };
    println!("\n{}", table(&summaries));
    if !check {
        return ExitCode::SUCCESS;
    }
    let verdicts = budgets::check(&BUDGETS, &summaries);
    for verdict in &verdicts {
        println!("{verdict}");
    }
    let failed = verdicts.iter().filter(|v| !v.passed()).count();
    if verdicts.is_empty() {
        println!("bench: no budget covers these workloads");
    } else if failed == 0 {
        println!("== bench: budget limits passed: {0} of {0}", verdicts.len());
    } else {
        println!(
            "== bench: budget limits failed: {failed} of {}",
            verdicts.len()
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn parsed(args: &[&str]) -> Result<Request, CliError> {
        parse(Args::new(args.iter().copied()))
    }

    #[test]
    fn command_lines() {
        assert_eq!(
            parsed(&[]),
            Ok(Request::Run {
                filter: None,
                check: false
            })
        );
        assert_eq!(
            parsed(&["--check", "point"]),
            Ok(Request::Run {
                filter: Some("point".to_owned()),
                check: true
            })
        );
        assert_eq!(
            parsed(&["--check", "--", "-odd"]),
            Ok(Request::Run {
                filter: Some("-odd".to_owned()),
                check: true
            })
        );
        assert_eq!(parsed(&["-h"]), Ok(Request::Help));
        assert_eq!(parsed(&["read", "--help"]), Ok(Request::Help));
        assert_eq!(
            parsed(&["--fast"]),
            Err(CliError::UnknownOption("--fast".to_owned()))
        );
        assert_eq!(
            parsed(&["a", "b"]),
            Err(CliError::UnexpectedArgument("b".to_owned()))
        );
    }

    fn names(workloads: &[Box<dyn Workload>]) -> Vec<&'static str> {
        workloads.iter().map(|w| w.name()).collect()
    }

    #[test]
    fn a_filter_selects_the_workloads_whose_names_contain_it() {
        assert_eq!(names(&select(workloads::all(), None)).len(), 11);
        assert_eq!(
            names(&select(workloads::all(), Some("ycsb_"))),
            ["ycsb_a", "ycsb_b", "ycsb_c", "ycsb_e", "ycsb_f"]
        );
        assert_eq!(
            names(&select(workloads::all(), Some("point_read_cached"))),
            ["point_read_cached"]
        );
        assert!(select(workloads::all(), Some("nothing")).is_empty());
    }

    fn summary() -> Summary {
        let mut run = Run::timed(vec![4_000, 5_000, 6_000], Duration::from_millis(10));
        run.bytes = 3_000_000;
        run.write_amp = Some(6.07);
        run.extra = vec![("share", 0.25), ("nan", f64::NAN)];
        Summary::of("w", vec![run])
    }

    #[test]
    fn the_table_shows_each_number_in_its_unit() {
        let text = table(&[summary()]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        let cells: Vec<&str> = lines[1].split_whitespace().collect();
        assert_eq!(
            cells,
            [
                "w", "5", "µs", "6", "µs", "6", "µs", "300", "300", "MB/s", "6.07×", "-"
            ]
        );
        assert_eq!(lines[2], "    share: 0.25");
        assert_eq!(lines[3], "    nan: NaN");
    }

    #[test]
    fn the_results_file_is_json_with_the_machine_and_each_run() {
        let machine = vec![("cpu", "a CPU".to_owned())];
        let text = results_json(&summary(), &machine);
        let value =
            json::parse(&text, softshell_core::limits::Limits::default()).expect("valid JSON");
        let root = value.as_object().expect("an object");
        assert_eq!(root.get("workload").and_then(Value::as_str), Some("w"));
        let cpu = root
            .get("machine")
            .and_then(Value::as_object)
            .and_then(|m| m.get("cpu"))
            .and_then(Value::as_str);
        assert_eq!(cpu, Some("a CPU"));
        assert_eq!(root.get("runs").and_then(Value::as_i64), Some(10));
        assert_eq!(root.get("p50_ns").and_then(Value::as_f64), Some(5_000.0));
        assert_eq!(root.get("ops_per_sec").and_then(Value::as_f64), Some(300.0));
        assert_eq!(
            root.get("bytes_per_sec").and_then(Value::as_f64),
            Some(300_000_000.0)
        );
        assert!(root.get("space_amplification").is_some_and(Value::is_null));
        let extra = root.get("extra").and_then(Value::as_object).expect("extra");
        assert_eq!(extra.get("share").and_then(Value::as_f64), Some(0.25));
        assert!(extra.get("nan").is_some_and(Value::is_null));
        let runs = root
            .get("each_run")
            .and_then(Value::as_array)
            .expect("runs");
        assert_eq!(runs.len(), 1);
        let run = runs[0].as_object().expect("an object");
        assert_eq!(run.get("ops").and_then(Value::as_i64), Some(3));
        assert_eq!(
            run.get("elapsed_ns").and_then(Value::as_i64),
            Some(10_000_000)
        );
        assert_eq!(run.get("p99_ns").and_then(Value::as_f64), Some(6_000.0));
        assert_eq!(
            run.get("write_amplification").and_then(Value::as_f64),
            Some(6.07)
        );
        assert!(text.ends_with("}\n"));
    }

    #[test]
    fn usage_names_every_option() {
        assert!(USAGE.starts_with("usage: softshell-bench [--check] [--] [<filter>]\n"));
        assert!(USAGE.contains("\n--check "));
    }
}
