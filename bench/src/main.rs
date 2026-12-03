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

//! `softshell-bench` will hold the benchmark workloads that measure each performance budget, and
//! the `crash-workload` binary that crash runs kill.
//!
//! Its design is in "Benchmarks" and "Crash runs" in `docs/subsystems/cli-and-tools.md`. Roadmap
//! tasks M3.8, M4.5, M5.3, M6.5, M7.2, and M8.2 will build it.

// Printing is this binary's job ("Workspace layout" in `docs/01-architecture.md`).
#![allow(clippy::print_stdout, clippy::print_stderr)]

fn main() {}
