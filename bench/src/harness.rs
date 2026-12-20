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

//! The harness every workload runs in: one warm-up run, then [`RUNS`]
//! timed runs, each on the real file system, and the summary of their
//! results that the table, the JSON file, and the budgets read.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use softshell_platform::vfs::Vfs;

use crate::error::BenchError;

/// The timed runs after the warm-up ("Benchmarks" in
/// `docs/subsystems/cli-and-tools.md`).
pub(crate) const RUNS: u32 = 10;

/// The file system every benchmark runs on: `OsVfs`, the real one.
///
/// # Errors
///
/// [`BenchError::NoOsVfs`] on a target where `softshell-platform` doesn't
/// build `OsVfs` yet.
pub(crate) fn real_fs() -> Result<Arc<dyn Vfs>, BenchError> {
    os_vfs().ok_or(BenchError::NoOsVfs)
}

// `OsVfs` is built on Linux only until roadmap tasks M1.3 (macOS) and M1.4
// (Windows), so `os_vfs` is gated on Linux (ADR-0022). It returns an
// `Option` rather than the error, so `BenchError::NoOsVfs` is built on every
// target and is never dead code.
#[cfg(target_os = "linux")]
fn os_vfs() -> Option<Arc<dyn Vfs>> {
    Some(Arc::new(softshell_platform::os::OsVfs::new()))
}

#[cfg(not(target_os = "linux"))]
fn os_vfs() -> Option<Arc<dyn Vfs>> {
    None
}

/// Where a workload runs: a scratch directory of its own on the real file
/// system, which the harness empties before the workload starts and removes
/// after it ends.
pub(crate) struct Env {
    /// The scratch directory.
    pub(crate) dir: PathBuf,
    /// The file system the databases use: [`real_fs`] in the benchmarks.
    pub(crate) vfs: Arc<dyn Vfs>,
}

impl Env {
    /// An environment whose scratch directory is `dir`, with databases on
    /// `vfs`.
    pub(crate) fn new(dir: PathBuf, vfs: Arc<dyn Vfs>) -> Self {
        Self { dir, vfs }
    }

    /// A fresh, empty directory `name` inside the scratch directory, for
    /// one database.
    pub(crate) fn fresh(&self, name: &str) -> Result<PathBuf, BenchError> {
        let dir = self.dir.join(name);
        remove_dir(&dir)?;
        std::fs::create_dir_all(&dir)
            .map_err(BenchError::io(format!("creating {}", dir.display())))?;
        Ok(dir)
    }
}

/// Removes `dir` and everything in it, if it exists.
pub(crate) fn remove_dir(dir: &Path) -> Result<(), BenchError> {
    match std::fs::remove_dir_all(dir) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            Err(BenchError::io(format!("removing {}", dir.display()))(err))
        }
        _ => Ok(()),
    }
}

/// A benchmark workload.
pub(crate) trait Workload {
    /// Its name, as `cargo xtask bench <filter>` matches it and its results
    /// file is named.
    fn name(&self) -> &'static str;

    /// Work done once before the warm-up run, such as loading the database
    /// that every run reads. Not timed.
    ///
    /// # Errors
    ///
    /// Whatever stops the setup.
    fn prepare(&mut self, _env: &Env) -> Result<(), BenchError> {
        Ok(())
    }

    /// One run. `run` is 0 for the warm-up and 1 to [`RUNS`] for the timed
    /// runs; workloads seed their generators with it, so each run sees
    /// different data and every run of the benchmark sees the same.
    ///
    /// # Errors
    ///
    /// Whatever stops the run.
    fn run(&mut self, env: &Env, run: u32) -> Result<Run, BenchError>;

    /// Work done once after the last run, or after an error, such as
    /// closing the database that [`prepare`](Self::prepare) opened. Not
    /// timed.
    ///
    /// # Errors
    ///
    /// Whatever stops it.
    fn finish(&mut self) -> Result<(), BenchError> {
        Ok(())
    }
}

/// The error of a workload's run before its [`Workload::prepare`].
pub(crate) const NOT_PREPARED: BenchError =
    BenchError::Broken("the workload ran before its preparation");

/// What one run measured.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Run {
    /// Each timed operation's latency, in nanoseconds, in no order.
    pub(crate) latencies: Vec<u64>,
    /// The operations the run did, for its throughput.
    pub(crate) ops: u64,
    /// The bytes of keys and values the run processed, for workloads whose
    /// budget is a data rate; 0 for the others.
    pub(crate) bytes: u64,
    /// How long the timed part of the run took.
    pub(crate) elapsed: Duration,
    /// Write amplification, for workloads that measure it.
    pub(crate) write_amp: Option<f64>,
    /// Space amplification, for workloads that measure it.
    pub(crate) space_amp: Option<f64>,
    /// Other numbers the workload reports, by name, in the order it gives
    /// them.
    pub(crate) extra: Vec<(&'static str, f64)>,
}

impl Run {
    /// A run of `ops` operations, each timed in `latencies`, that took
    /// `elapsed`.
    pub(crate) fn timed(latencies: Vec<u64>, elapsed: Duration) -> Self {
        Self {
            ops: u64::try_from(latencies.len()).unwrap_or(u64::MAX),
            latencies,
            elapsed,
            ..Self::default()
        }
    }

    /// Operations per second.
    fn ops_per_sec(&self) -> f64 {
        per_sec(self.ops, self.elapsed)
    }
}

/// `count / elapsed`, per second; 0 when no time passed.
pub(crate) fn per_sec(count: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs > 0.0 {
        // `as` rounds a count past 2^53 to the nearest `f64`, which moves
        // the rate by less than one part in 2^52.
        count as f64 / secs
    } else {
        0.0
    }
}

/// The nanoseconds `start.elapsed()` took, saturating at `u64::MAX`.
pub(crate) fn nanos_since(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// The value at percentile `p` (0 to 100) of `sorted`, which is sorted in
/// ascending order, by the nearest-rank method: the smallest value with at
/// least `p` percent of the values at or below it. `None` when `sorted` is
/// empty.
pub(crate) fn percentile(sorted: &[u64], p: u32) -> Option<u64> {
    let n = sorted.len();
    // ceil(p × n / 100), at least 1: the rank of the value, from 1.
    let rank = (u128::from(p.min(100)) * n as u128).div_ceil(100).max(1);
    let index = usize::try_from(rank - 1).ok()?;
    sorted.get(index).copied()
}

/// The median of `values`: the middle value, or the mean of the two middle
/// values when there is an even number. `None` when `values` is empty.
pub(crate) fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let upper = *sorted.get(n / 2)?;
    if n % 2 == 1 {
        Some(upper)
    } else {
        Some(f64::midpoint(*sorted.get(n / 2 - 1)?, upper))
    }
}

/// The results of a workload's timed runs, as the table, the JSON file,
/// and the budgets report them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Summary {
    /// The workload's name.
    pub(crate) workload: &'static str,
    /// The median of the runs' median latencies, in nanoseconds.
    pub(crate) p50: Option<f64>,
    /// The median of the runs' 95th-percentile latencies, in nanoseconds.
    pub(crate) p95: Option<f64>,
    /// The median of the runs' 99th-percentile latencies, in nanoseconds.
    pub(crate) p99: Option<f64>,
    /// The median of the runs' operations per second.
    pub(crate) ops_per_sec: Option<f64>,
    /// The median of the runs' bytes per second, for workloads that count
    /// bytes.
    pub(crate) bytes_per_sec: Option<f64>,
    /// The median of the runs' write amplification.
    pub(crate) write_amp: Option<f64>,
    /// The median of the runs' space amplification.
    pub(crate) space_amp: Option<f64>,
    /// The median of each extra number, in the order the runs give them.
    pub(crate) extra: Vec<(&'static str, f64)>,
    /// The runs, in order.
    pub(crate) runs: Vec<Run>,
}

impl Summary {
    /// The summary of `runs`, the timed runs of `workload`.
    pub(crate) fn of(workload: &'static str, runs: Vec<Run>) -> Self {
        let each = |f: &dyn Fn(&Run) -> Option<f64>| -> Option<f64> {
            let values: Vec<f64> = runs.iter().filter_map(f).collect();
            if values.len() == runs.len() {
                median(&values)
            } else {
                None
            }
        };
        let latency = |p: u32| {
            move |run: &Run| {
                let mut sorted = run.latencies.clone();
                sorted.sort_unstable();
                // `as` is exact for latencies below 2^53 ns, about 104 days.
                percentile(&sorted, p).map(|ns| ns as f64)
            }
        };
        let extra = runs.first().map_or_else(Vec::new, |first| {
            first
                .extra
                .iter()
                .filter_map(|&(name, _)| {
                    let value = each(&|run: &Run| {
                        run.extra.iter().find(|(n, _)| *n == name).map(|&(_, v)| v)
                    })?;
                    Some((name, value))
                })
                .collect()
        });
        Self {
            workload,
            p50: each(&latency(50)),
            p95: each(&latency(95)),
            p99: each(&latency(99)),
            ops_per_sec: each(&|run: &Run| (run.ops > 0).then(|| run.ops_per_sec())),
            bytes_per_sec: each(&|run: &Run| {
                (run.bytes > 0).then(|| per_sec(run.bytes, run.elapsed))
            }),
            write_amp: each(&|run: &Run| run.write_amp),
            space_amp: each(&|run: &Run| run.space_amp),
            extra,
            runs,
        }
    }
}

/// Runs `workload` over `vfs` in a fresh scratch directory `dir`: its
/// preparation, a warm-up run whose results are dropped, then [`RUNS`]
/// timed runs, then its [`finish`](Workload::finish). `progress` hears
/// about each run as it ends. The workload finishes, and the scratch
/// directory is removed, even after an error.
///
/// # Errors
///
/// The first error of the workload, of its finish, or of emptying or
/// removing `dir`.
pub(crate) fn measure(
    workload: &mut dyn Workload,
    vfs: &Arc<dyn Vfs>,
    dir: &Path,
    progress: &mut dyn FnMut(u32, &Run),
) -> Result<Summary, BenchError> {
    remove_dir(dir)?;
    std::fs::create_dir_all(dir).map_err(BenchError::io(format!("creating {}", dir.display())))?;
    let env = Env::new(dir.to_path_buf(), Arc::clone(vfs));
    let result = (|| {
        workload.prepare(&env)?;
        let mut runs = Vec::new();
        for run in 0..=RUNS {
            let result = workload.run(&env, run)?;
            progress(run, &result);
            if run > 0 {
                runs.push(result);
            }
        }
        Ok(Summary::of(workload.name(), runs))
    })();
    let finished = workload.finish();
    let removed = remove_dir(dir);
    let summary = result?;
    finished?;
    removed?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_is_nearest_rank() {
        let values: Vec<u64> = (1..=10).collect();
        assert_eq!(percentile(&values, 50), Some(5));
        assert_eq!(percentile(&values, 95), Some(10));
        assert_eq!(percentile(&values, 99), Some(10));
        assert_eq!(percentile(&values, 0), Some(1));
        assert_eq!(percentile(&values, 100), Some(10));
        assert_eq!(percentile(&values, 10), Some(1));
        assert_eq!(percentile(&values, 11), Some(2));
        let hundred: Vec<u64> = (1..=100).collect();
        assert_eq!(percentile(&hundred, 95), Some(95));
        assert_eq!(percentile(&hundred, 99), Some(99));
        assert_eq!(percentile(&[7], 50), Some(7));
        assert_eq!(percentile(&[], 50), None);
    }

    #[test]
    fn median_takes_the_middle_or_the_mean_of_the_two_middles() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]), Some(2.5));
        assert_eq!(median(&[5.0]), Some(5.0));
        assert_eq!(median(&[]), None);
    }

    #[test]
    fn per_sec_divides_by_the_elapsed_time() {
        assert_eq!(per_sec(500, Duration::from_millis(250)), 2000.0);
        assert_eq!(per_sec(500, Duration::ZERO), 0.0);
    }

    fn run(latencies: &[u64], bytes: u64, millis: u64) -> Run {
        Run {
            bytes,
            ..Run::timed(latencies.to_vec(), Duration::from_millis(millis))
        }
    }

    #[test]
    fn summary_takes_the_median_of_each_runs_numbers() {
        let mut runs = vec![
            run(&[10, 20, 30, 40], 1_000, 1_000),
            run(&[100, 200, 300, 400], 3_000, 1_000),
            run(&[1, 2, 3, 4], 2_000, 2_000),
        ];
        for (run, amp) in runs.iter_mut().zip([2.0, 4.0, 3.0]) {
            run.write_amp = Some(amp);
            run.extra = vec![("share", amp / 10.0)];
        }
        let summary = Summary::of("w", runs.clone());
        assert_eq!(summary.workload, "w");
        // The runs' medians are 20, 200, and 2; their median is 20.
        assert_eq!(summary.p50, Some(20.0));
        // The runs' p95s and p99s are 40, 400, and 4.
        assert_eq!(summary.p95, Some(40.0));
        assert_eq!(summary.p99, Some(40.0));
        // 4 ops in 1 s, 1 s, and 2 s.
        assert_eq!(summary.ops_per_sec, Some(4.0));
        // 1,000, 3,000, and 1,000 bytes per second.
        assert_eq!(summary.bytes_per_sec, Some(1_000.0));
        assert_eq!(summary.write_amp, Some(3.0));
        assert_eq!(summary.space_amp, None);
        assert_eq!(summary.extra, [("share", 0.3)]);
        assert_eq!(summary.runs, runs);
    }

    #[test]
    fn summary_leaves_out_a_number_some_run_lacks() {
        let mut runs = vec![run(&[1], 0, 1), run(&[2], 0, 1)];
        runs[0].space_amp = Some(1.1);
        runs[0].extra = vec![("only_first", 1.0)];
        let summary = Summary::of("w", runs);
        assert_eq!(summary.space_amp, None);
        assert_eq!(summary.bytes_per_sec, None);
        assert!(summary.extra.is_empty());
    }

    #[test]
    fn summary_of_runs_without_latencies_has_none() {
        let summary = Summary::of("w", vec![Run::default()]);
        assert_eq!((summary.p50, summary.ops_per_sec), (None, None));
    }

    /// A workload that records the runs the harness asks for.
    struct Recorder {
        prepared: bool,
        runs: Vec<u32>,
        fail_at: Option<u32>,
        finished: bool,
    }

    impl Workload for Recorder {
        fn name(&self) -> &'static str {
            "recorder"
        }

        fn prepare(&mut self, env: &Env) -> Result<(), BenchError> {
            assert!(env.dir.is_dir());
            self.prepared = true;
            Ok(())
        }

        fn run(&mut self, env: &Env, run: u32) -> Result<Run, BenchError> {
            assert!(self.prepared);
            std::fs::write(env.fresh("db")?.join("file"), b"x")
                .map_err(BenchError::io("writing"))?;
            self.runs.push(run);
            if self.fail_at == Some(run) {
                return Err(BenchError::io("failing")(std::io::Error::other("planned")));
            }
            Ok(Run::timed(vec![u64::from(run)], Duration::from_secs(1)))
        }

        fn finish(&mut self) -> Result<(), BenchError> {
            self.finished = true;
            Ok(())
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("softshell-bench-{name}-{}", std::process::id()));
        remove_dir(&dir).expect("removed");
        dir
    }

    /// The harness's own file operations use the scratch directory on
    /// disk; `Recorder` opens no database, so it needs no `OsVfs`.
    fn mem() -> Arc<dyn Vfs> {
        Arc::new(softshell_platform::mem::MemVfs::new())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_real_file_system_writes_to_the_disk() {
        let dir = scratch("real-fs");
        std::fs::create_dir_all(&dir).expect("created");
        let vfs = real_fs().expect("OsVfs is built on Linux");
        drop(vfs.create_new(&dir.join("file")).expect("created"));
        assert!(dir.join("file").is_file());
        remove_dir(&dir).expect("removed");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn the_real_file_system_is_refused_where_os_vfs_is_not_built() {
        let Err(err) = real_fs() else {
            panic!("OsVfs is built on Linux only");
        };
        assert!(matches!(err, BenchError::NoOsVfs));
        assert_eq!(
            err.to_string(),
            "the benchmarks need OsVfs, the real file system, which is built on Linux only \
             until roadmap tasks M1.3 (macOS) and M1.4 (Windows)"
        );
    }

    #[test]
    fn measure_warms_up_then_times_ten_runs_and_removes_its_directory() {
        let dir = scratch("measure");
        let mut workload = Recorder {
            prepared: false,
            runs: Vec::new(),
            fail_at: None,
            finished: false,
        };
        let mut heard = Vec::new();
        let summary = measure(&mut workload, &mem(), &dir, &mut |run, _| heard.push(run))
            .expect("the workload runs");
        let all: Vec<u32> = (0..=RUNS).collect();
        assert_eq!(workload.runs, all);
        assert_eq!(heard, all);
        // The warm-up, run 0, is left out.
        assert_eq!(summary.runs.len(), 10);
        assert_eq!(summary.runs[0].latencies, [1]);
        assert_eq!(summary.p50, Some(5.5));
        assert!(workload.finished);
        assert!(!dir.exists());
    }

    #[test]
    fn measure_removes_its_directory_after_an_error() {
        let dir = scratch("measure-error");
        let mut workload = Recorder {
            prepared: false,
            runs: Vec::new(),
            fail_at: Some(3),
            finished: false,
        };
        let err = measure(&mut workload, &mem(), &dir, &mut |_, _| {}).expect_err("run 3 fails");
        assert!(matches!(err, BenchError::Io { ref doing, .. } if doing == "failing"));
        assert_eq!(workload.runs, [0, 1, 2, 3]);
        assert!(workload.finished);
        assert!(!dir.exists());
    }
}
