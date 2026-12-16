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

//! The machine the benchmarks run on: whether it is the reference machine
//! that `--check` requires, its description for the results files, and the
//! CPU time the process has used.
//!
//! Each reads a Linux file under `/proc` or `/sys` with the standard
//! library, and reports nothing on an OS without it, so no code here
//! depends on the platform. The reference machine runs Linux.

use std::time::Duration;

/// The CPU model of the reference machine in `docs/00-overview.md`.
pub(crate) const REFERENCE_CPU: &str = "i7-11800H";

/// The first `model name` in `cpuinfo`, the text of `/proc/cpuinfo`.
pub(crate) fn cpu_model(cpuinfo: &str) -> Option<&str> {
    cpuinfo.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "model name").then(|| value.trim())
    })
}

/// Whether `cpuinfo`, the text of `/proc/cpuinfo`, describes the reference
/// machine's CPU.
pub(crate) fn is_reference(cpuinfo: &str) -> bool {
    cpu_model(cpuinfo).is_some_and(|model| model.contains(REFERENCE_CPU))
}

/// The text of `path`, trimmed, or `None` when it can't be read.
fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
}

/// What a results file records about the machine, in the order it lists
/// them: each a name and its value, or "unknown".
pub(crate) fn describe() -> Vec<(&'static str, String)> {
    let cpuinfo = read("/proc/cpuinfo").unwrap_or_default();
    let unknown = || "unknown".to_owned();
    let memory = read("/proc/meminfo").and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))
            .map(|value| value.trim().to_owned())
    });
    vec![
        (
            "cpu",
            cpu_model(&cpuinfo).map_or_else(unknown, str::to_owned),
        ),
        (
            "threads",
            std::thread::available_parallelism().map_or_else(|_| unknown(), |n| n.to_string()),
        ),
        ("memory", memory.unwrap_or_else(unknown)),
        ("os", std::env::consts::OS.to_owned()),
        ("arch", std::env::consts::ARCH.to_owned()),
        (
            "kernel",
            read("/proc/sys/kernel/osrelease").unwrap_or_else(unknown),
        ),
        (
            "cpu_governor",
            read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor").unwrap_or_else(unknown),
        ),
        (
            "load_average",
            read("/proc/loadavg").map_or_else(unknown, |text| load_averages(&text)),
        ),
    ]
}

/// The 1-, 5-, and 15-minute load averages at the start of `loadavg`, the
/// text of `/proc/loadavg`, without the process counts after them.
fn load_averages(loadavg: &str) -> String {
    loadavg
        .split_whitespace()
        .take(3)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Linux reports CPU time in `/proc` in ticks of 1/100 s (`USER_HZ`),
/// which is 100 on every architecture Linux supports today.
const TICK: Duration = Duration::from_millis(10);

/// The user and system CPU time in `stat`, the text of `/proc/self/stat`:
/// the 14th and 15th fields, which count every thread of the process,
/// including threads that have ended.
pub(crate) fn cpu_time(stat: &str) -> Option<Duration> {
    // The second field, the command name, is in parentheses and may hold
    // spaces, so fields are counted from the last `)`: the state is the
    // third field.
    let (_, rest) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let ticks = |field: usize| fields.get(field - 3)?.parse::<u32>().ok();
    let total = ticks(14)?.checked_add(ticks(15)?)?;
    TICK.checked_mul(total)
}

/// The CPU time this process has used, on Linux; `None` elsewhere.
pub(crate) fn process_cpu_time() -> Option<Duration> {
    cpu_time(&std::fs::read_to_string("/proc/self/stat").ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CPUINFO: &str = "processor\t: 0\nvendor_id\t: GenuineIntel\n\
        model name\t: 11th Gen Intel(R) Core(TM) i7-11800H @ 2.30GHz\nflags\t\t: fpu\n\n\
        processor\t: 1\nmodel name\t: something else\n";

    #[test]
    fn finds_the_first_cpu_model() {
        assert_eq!(
            cpu_model(CPUINFO),
            Some("11th Gen Intel(R) Core(TM) i7-11800H @ 2.30GHz")
        );
        assert_eq!(cpu_model("processor\t: 0\n"), None);
        assert_eq!(cpu_model(""), None);
    }

    #[test]
    fn recognizes_the_reference_cpu_only() {
        assert!(is_reference(CPUINFO));
        assert!(!is_reference(
            "model name\t: 11th Gen Intel(R) Core(TM) i7-1185G7 @ 3.00GHz\n"
        ));
        assert!(!is_reference("model name\t: Apple M2\n"));
        // Only the model name counts, not another line that mentions it.
        assert!(!is_reference(
            "flags\t: i7-11800H\nmodel name\t: AMD EPYC\n"
        ));
        assert!(!is_reference(""));
    }

    #[test]
    fn reads_user_and_system_time_from_stat() {
        // A command name with spaces and a `)` in it.
        let stat = "4242 (softshell (b) x) R 1 2 3 4 5 6 7 8 9 10 250 50 0 0 20 0 9";
        assert_eq!(cpu_time(stat), Some(Duration::from_secs(3)));
        assert_eq!(cpu_time("4242 (x) R 1 2 3"), None);
        assert_eq!(cpu_time("no parentheses"), None);
        assert_eq!(cpu_time("1 (x) R 1 2 3 4 5 6 7 8 9 10 nan 5 0"), None);
    }

    #[test]
    fn this_process_has_used_cpu_time_on_linux() {
        if std::env::consts::OS == "linux" {
            assert!(process_cpu_time().is_some());
        } else {
            assert_eq!(process_cpu_time(), None);
        }
    }

    #[test]
    fn keeps_only_the_three_load_averages() {
        assert_eq!(
            load_averages("11.42 12.56 14.50 13/3042 2391483\n"),
            "11.42 12.56 14.50"
        );
        assert_eq!(load_averages(""), "");
    }

    #[test]
    fn describes_the_machine_in_a_fixed_order() {
        let names: Vec<&str> = describe().iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "cpu",
                "threads",
                "memory",
                "os",
                "arch",
                "kernel",
                "cpu_governor",
                "load_average"
            ]
        );
    }
}
