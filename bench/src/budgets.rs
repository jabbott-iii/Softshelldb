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

//! The performance budgets that `--check` enforces, each declared once
//! here and named by its row of the Budgets table in
//! `docs/00-overview.md`, which `budgets_match_overview` compares with
//! this file.

use std::fmt;

use crate::harness::Summary;

/// One row of the Budgets table in `docs/00-overview.md` that a workload
/// measures.
#[derive(Debug, PartialEq)]
pub(crate) struct Budget {
    /// The workload that measures it.
    pub(crate) workload: &'static str,
    /// The roadmap task the table names in its "Measured in" column.
    pub(crate) task: &'static str,
    /// The row's "Budget" cell, exactly.
    pub(crate) row: &'static str,
    /// The row's "Target" cell, exactly.
    pub(crate) target: &'static str,
    /// The limits the target states, in the order it states them.
    pub(crate) limits: &'static [Limit],
}

/// One number a result must stay within.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Limit {
    /// What is measured.
    pub(crate) metric: Metric,
    /// Which side of `value` passes.
    pub(crate) bound: Bound,
    /// The limit, in the metric's unit.
    pub(crate) value: f64,
}

/// What a [`Limit`] measures, and the [`Summary`] field it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Metric {
    /// The median latency of an operation, in nanoseconds, written
    /// "p50 ≤ 5 µs".
    P50,
    /// The median time of a workload whose runs time one operation each,
    /// in nanoseconds, written "≤ 2 s".
    Time,
    /// Operations per second, written with the unit named, such as
    /// "≥ 300,000 reads/s".
    Rate(&'static str),
    /// Bytes per second, written in MB/s or GB/s, 10^6 and 10^9 bytes.
    Bytes,
    /// Write amplification, written "≤ 15 ×".
    WriteAmp,
    /// Space amplification, written "≤ 1.3 ×".
    SpaceAmp,
}

/// Which side of a [`Limit`] passes. The limit itself passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bound {
    /// The result must not be above the limit.
    AtMost,
    /// The result must not be below the limit.
    AtLeast,
}

/// The task whose rows of the Budgets table this file declares. Later tasks
/// add theirs: M5.3, M6.5, and M7.2.
const M4_5: &str = "M4.5";

/// Every budget a workload measures today.
pub(crate) static BUDGETS: [Budget; 7] = [
    Budget {
        workload: "point_read_cached",
        task: M4_5,
        row: "Point read, key in the block cache",
        target: "p50 ≤ 5 µs, and ≥ 300,000 reads/s on one thread",
        limits: &[
            Limit {
                metric: Metric::P50,
                bound: Bound::AtMost,
                value: 5_000.0,
            },
            Limit {
                metric: Metric::Rate("reads/s"),
                bound: Bound::AtLeast,
                value: 300_000.0,
            },
        ],
    },
    Budget {
        workload: "random_write",
        task: M4_5,
        row: "Random writes, 100-byte values, no sync per commit",
        target: "≥ 200,000 writes/s",
        limits: &[Limit {
            metric: Metric::Rate("writes/s"),
            bound: Bound::AtLeast,
            value: 200_000.0,
        }],
    },
    Budget {
        workload: "bulk_load_sorted",
        task: M4_5,
        row: "Bulk load of sorted keys",
        target: "≥ 100 MB/s",
        limits: &[Limit {
            metric: Metric::Bytes,
            bound: Bound::AtLeast,
            value: 100e6,
        }],
    },
    Budget {
        workload: "recovery_64mib_wal",
        task: M4_5,
        row: "Open after a crash with a 64 MiB WAL",
        target: "≤ 2 s",
        limits: &[Limit {
            metric: Metric::Time,
            bound: Bound::AtMost,
            value: 2e9,
        }],
    },
    Budget {
        workload: "amplification",
        task: M4_5,
        row: "Space amplification at steady state",
        target: "≤ 1.3 × the live data",
        limits: &[Limit {
            metric: Metric::SpaceAmp,
            bound: Bound::AtMost,
            value: 1.3,
        }],
    },
    Budget {
        workload: "amplification",
        task: M4_5,
        row: "Write amplification",
        target: "≤ 15 × the bytes written by callers",
        limits: &[Limit {
            metric: Metric::WriteAmp,
            bound: Bound::AtMost,
            value: 15.0,
        }],
    },
    Budget {
        workload: "crc32c",
        task: M4_5,
        row: "Software CRC-32C, one thread",
        target: "≥ 1.4 GB/s (1.56–1.59 GB/s measured on 2026-12-02 with the pre-reset code)",
        limits: &[Limit {
            metric: Metric::Bytes,
            bound: Bound::AtLeast,
            value: 1.4e9,
        }],
    },
];

impl Limit {
    /// The result `summary` gives for this limit's metric, if it measured
    /// one.
    pub(crate) fn measured(&self, summary: &Summary) -> Option<f64> {
        match self.metric {
            Metric::P50 | Metric::Time => summary.p50,
            Metric::Rate(_) => summary.ops_per_sec,
            Metric::Bytes => summary.bytes_per_sec,
            Metric::WriteAmp => summary.write_amp,
            Metric::SpaceAmp => summary.space_amp,
        }
    }

    /// Whether `measured` is within the limit. NaN never is.
    pub(crate) fn passes(&self, measured: f64) -> bool {
        match self.bound {
            Bound::AtMost => measured <= self.value,
            Bound::AtLeast => measured >= self.value,
        }
    }

    /// `value`, a result of this limit's metric, in the metric's unit, as
    /// the table and the verdicts print it: "4.3 µs", "312,000 reads/s".
    pub(crate) fn show(&self, value: f64) -> String {
        match self.metric {
            Metric::P50 | Metric::Time => duration(value),
            Metric::Rate(unit) => format!("{} {unit}", number(value)),
            Metric::Bytes => byte_rate(value),
            Metric::WriteAmp | Metric::SpaceAmp => format!("{} ×", number(value)),
        }
    }
}

/// The limit as the overview's Target column writes it, such as
/// "p50 ≤ 5 µs" or "≥ 300,000 reads/s".
impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = match self.bound {
            Bound::AtMost => "≤",
            Bound::AtLeast => "≥",
        };
        if self.metric == Metric::P50 {
            f.write_str("p50 ")?;
        }
        write!(f, "{sign} {}", self.show(self.value))
    }
}

/// `ns` nanoseconds in the largest unit that keeps it at 1 or more:
/// "5 µs", "2 s", "812 ns".
pub(crate) fn duration(ns: f64) -> String {
    let (value, unit) = if ns >= 1e9 {
        (ns / 1e9, "s")
    } else if ns >= 1e6 {
        (ns / 1e6, "ms")
    } else if ns >= 1e3 {
        (ns / 1e3, "µs")
    } else {
        (ns, "ns")
    };
    format!("{} {unit}", number(value))
}

/// `bytes_per_sec` in GB/s from 10^9 bytes per second, and in MB/s below.
pub(crate) fn byte_rate(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1e9 {
        format!("{} GB/s", number(bytes_per_sec / 1e9))
    } else {
        format!("{} MB/s", number(bytes_per_sec / 1e6))
    }
}

/// `value` as prose writes numbers: whole numbers with thousands
/// separators from 10,000 up, and others to three significant digits,
/// without trailing zeros.
pub(crate) fn number(value: f64) -> String {
    if !value.is_finite() {
        return format!("{value}");
    }
    let rounded = value.round();
    if (value - rounded).abs() < 1e-9 * value.abs().max(1.0) || value.abs() >= 1_000.0 {
        // Whole, or large enough that digits after the point say nothing.
        // `as` saturates a value past `i64`'s range, which no result reaches.
        let whole = rounded as i64;
        let digits = whole.unsigned_abs().to_string();
        let sign = if whole < 0 { "-" } else { "" };
        if whole.unsigned_abs() < 10_000 {
            return format!("{sign}{digits}");
        }
        let mut grouped = String::new();
        for (i, digit) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                grouped.push(',');
            }
            grouped.push(digit);
        }
        return format!("{sign}{grouped}");
    }
    // Three significant digits.
    let magnitude = value.abs().log10().floor();
    let decimals = usize::try_from((2.0 - magnitude).max(0.0) as i64).unwrap_or(0);
    let text = format!("{value:.decimals$}");
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        text
    }
}

/// Whether one limit held, and what was measured.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Verdict {
    /// The budget the limit belongs to.
    pub(crate) budget: &'static Budget,
    /// The limit.
    pub(crate) limit: Limit,
    /// The result, or `None` when the workload measured none.
    pub(crate) measured: Option<f64>,
}

impl Verdict {
    /// Whether the limit held. A missing result fails.
    pub(crate) fn passed(&self) -> bool {
        self.measured.is_some_and(|value| self.limit.passes(value))
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let result = if self.passed() { "pass" } else { "FAIL" };
        let measured = self
            .measured
            .map_or_else(|| "nothing".to_owned(), |value| self.limit.show(value));
        write!(
            f,
            "{result}: {}: {}: measured {measured}",
            self.budget.row, self.limit
        )
    }
}

/// The verdict on every limit of every budget in `budgets` whose workload
/// has a summary in `summaries`, in the order of `budgets`.
pub(crate) fn check(budgets: &'static [Budget], summaries: &[Summary]) -> Vec<Verdict> {
    let mut verdicts = Vec::new();
    for budget in budgets {
        let Some(summary) = summaries.iter().find(|s| s.workload == budget.workload) else {
            continue;
        };
        for limit in budget.limits {
            verdicts.push(Verdict {
                budget,
                limit: *limit,
                measured: limit.measured(summary),
            });
        }
    }
    verdicts
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::harness::Run;

    /// A row of the Budgets table in `docs/00-overview.md`.
    #[derive(Debug, PartialEq, Eq)]
    struct Row {
        budget: String,
        target: String,
        measured_in: String,
    }

    /// The rows of the table under `## Budgets` in `overview`.
    fn overview_rows(overview: &str) -> Vec<Row> {
        // A Windows checkout with `core.autocrlf` ends each line with `\r\n`.
        let overview = overview.replace("\r\n", "\n");
        let section = overview
            .split("\n## Budgets\n")
            .nth(1)
            .expect("the overview has a Budgets section");
        let section = section.split("\n## ").next().unwrap_or(section);
        let mut lines = section
            .lines()
            .skip_while(|line| !line.starts_with("| Budget | Target | Measured in |"));
        assert!(lines.next().is_some(), "the Budgets table has its header");
        let separator = lines.next().expect("the header has a separator");
        assert!(separator.starts_with("| :-"), "{separator}");
        lines
            .take_while(|line| line.starts_with('|'))
            .map(|line| {
                let cells: Vec<&str> = line.trim_matches('|').split(" | ").map(str::trim).collect();
                let [budget, target, measured_in] = cells[..] else {
                    panic!("a row with three cells: {line}");
                };
                Row {
                    budget: budget.to_owned(),
                    target: target.to_owned(),
                    measured_in: measured_in.to_owned(),
                }
            })
            .collect()
    }

    /// A Budgets section as the overview writes it.
    const SECTION: &str = "# 00 — Overview\n\n## Budgets\n\nTargets.\n\n\
                           | Budget | Target | Measured in |\n| :- | :- | :- |\n\
                           | Point reads | ≥ 1 op/s | M4.5 |\n\n## Assumptions\n";

    #[test]
    fn overview_rows_reads_windows_line_endings() {
        let rows = vec![Row {
            budget: "Point reads".to_owned(),
            target: "≥ 1 op/s".to_owned(),
            measured_in: "M4.5".to_owned(),
        }];
        assert_eq!(overview_rows(SECTION), rows);
        // A Windows checkout with `core.autocrlf` ends each line with `\r\n`.
        assert_eq!(overview_rows(&SECTION.replace('\n', "\r\n")), rows);
    }

    #[test]
    fn budgets_match_overview() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/00-overview.md");
        let overview = std::fs::read_to_string(path).expect("the overview reads");
        let rows = overview_rows(&overview);
        assert!(rows.len() >= BUDGETS.len(), "{rows:?}");
        // Every budget names a row, with its target and task, exactly.
        for budget in &BUDGETS {
            let row = rows
                .iter()
                .find(|row| row.budget == budget.row)
                .unwrap_or_else(|| panic!("no row of the overview is {:?}", budget.row));
            assert_eq!(row.target, budget.target, "{}", budget.row);
            assert_eq!(row.measured_in, budget.task, "{}", budget.row);
        }
        // Every row measured in a task that this file covers has exactly
        // one budget (invariant 8 of docs/subsystems/cli-and-tools.md).
        let tasks: BTreeSet<&str> = BUDGETS.iter().map(|b| b.task).collect();
        for row in rows
            .iter()
            .filter(|row| tasks.contains(row.measured_in.as_str()))
        {
            let matching = BUDGETS.iter().filter(|b| b.row == row.budget).count();
            assert_eq!(matching, 1, "{}", row.budget);
        }
    }

    #[test]
    fn each_target_states_exactly_its_limits() {
        for budget in &BUDGETS {
            // The limits appear in the target, in order.
            let mut rest = budget.target;
            for limit in budget.limits {
                let text = limit.to_string();
                let at = rest
                    .find(&text)
                    .unwrap_or_else(|| panic!("{:?} lacks {text:?}", budget.target));
                rest = &rest[at + text.len()..];
            }
            // And the target states no other bound.
            let bounds = budget.target.matches(['≤', '≥']).count();
            assert_eq!(bounds, budget.limits.len(), "{}", budget.target);
        }
    }

    #[test]
    fn every_budget_has_a_workload() {
        let names: Vec<&str> = crate::workloads::all().iter().map(|w| w.name()).collect();
        for budget in &BUDGETS {
            assert_eq!(
                names
                    .iter()
                    .filter(|&&name| name == budget.workload)
                    .count(),
                1,
                "{}",
                budget.workload
            );
        }
    }

    #[test]
    fn limits_print_as_the_overview_writes_them() {
        let texts: Vec<String> = BUDGETS
            .iter()
            .flat_map(|b| b.limits.iter().map(ToString::to_string))
            .collect();
        assert_eq!(
            texts,
            [
                "p50 ≤ 5 µs",
                "≥ 300,000 reads/s",
                "≥ 200,000 writes/s",
                "≥ 100 MB/s",
                "≤ 2 s",
                "≤ 1.3 ×",
                "≤ 15 ×",
                "≥ 1.4 GB/s",
            ]
        );
    }

    #[test]
    fn numbers_print_as_prose_writes_them() {
        assert_eq!(number(5.0), "5");
        assert_eq!(number(9_999.0), "9999");
        assert_eq!(number(10_000.0), "10,000");
        assert_eq!(number(300_000.0), "300,000");
        assert_eq!(number(1_234_567.0), "1,234,567");
        assert_eq!(number(1.3), "1.3");
        assert_eq!(number(1.25), "1.25");
        assert_eq!(number(4.318), "4.32");
        assert_eq!(number(0.0412), "0.0412");
        assert_eq!(number(41.27), "41.3");
        assert_eq!(number(312.6), "313");
        assert_eq!(number(1_234.5), "1235");
        assert_eq!(number(0.0), "0");
        assert_eq!(number(-12_345.0), "-12,345");
        assert_eq!(duration(812.0), "812 ns");
        assert_eq!(duration(4_318.0), "4.32 µs");
        assert_eq!(duration(1.5e6), "1.5 ms");
        assert_eq!(duration(2e9), "2 s");
        assert_eq!(byte_rate(1.56e9), "1.56 GB/s");
        assert_eq!(byte_rate(99.5e6), "99.5 MB/s");
    }

    fn summary(workload: &'static str) -> Summary {
        Summary::of(workload, vec![Run::default()])
    }

    #[test]
    fn a_limit_passes_at_the_limit_and_fails_one_step_past_it() {
        let at_most = BUDGETS[3].limits[0];
        assert!(at_most.passes(2e9));
        assert!(!at_most.passes(2e9 + 1.0));
        let at_least = BUDGETS[1].limits[0];
        assert!(at_least.passes(200_000.0));
        assert!(!at_least.passes(199_999.9));
        assert!(!at_least.passes(f64::NAN));
        assert!(!at_most.passes(f64::NAN));
    }

    #[test]
    fn check_judges_every_limit_of_the_workloads_that_ran() {
        let mut reads = summary("point_read_cached");
        reads.p50 = Some(4_000.0);
        reads.ops_per_sec = Some(299_000.0);
        let mut amp = summary("amplification");
        amp.space_amp = Some(1.2);
        amp.write_amp = None;
        let verdicts = check(&BUDGETS, &[amp, reads]);
        let lines: Vec<String> = verdicts.iter().map(ToString::to_string).collect();
        assert_eq!(
            lines,
            [
                "pass: Point read, key in the block cache: p50 ≤ 5 µs: measured 4 µs",
                "FAIL: Point read, key in the block cache: ≥ 300,000 reads/s: \
                 measured 299,000 reads/s",
                "pass: Space amplification at steady state: ≤ 1.3 ×: measured 1.2 ×",
                "FAIL: Write amplification: ≤ 15 ×: measured nothing",
            ]
        );
        assert_eq!(
            verdicts.iter().map(Verdict::passed).collect::<Vec<_>>(),
            [true, false, true, false]
        );
    }

    #[test]
    fn check_skips_workloads_that_did_not_run() {
        assert!(check(&BUDGETS, &[summary("ycsb_a")]).is_empty());
        assert!(check(&BUDGETS, &[]).is_empty());
    }

    #[test]
    fn each_metric_reads_its_summary_field() {
        let mut s = summary("w");
        s.p50 = Some(1.0);
        s.ops_per_sec = Some(2.0);
        s.bytes_per_sec = Some(3.0);
        s.write_amp = Some(4.0);
        s.space_amp = Some(5.0);
        let read = |metric| {
            Limit {
                metric,
                bound: Bound::AtMost,
                value: 0.0,
            }
            .measured(&s)
        };
        assert_eq!(read(Metric::P50), Some(1.0));
        assert_eq!(read(Metric::Time), Some(1.0));
        assert_eq!(read(Metric::Rate("x/s")), Some(2.0));
        assert_eq!(read(Metric::Bytes), Some(3.0));
        assert_eq!(read(Metric::WriteAmp), Some(4.0));
        assert_eq!(read(Metric::SpaceAmp), Some(5.0));
    }
}
