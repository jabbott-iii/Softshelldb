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

//! `cargo xtask`, the workspace's build automation. It will run the guardrail checks, fuzz smoke,
//! crash runs, benchmarks, and the soak test.
//!
//! Its design is in "`xtask`" in `docs/subsystems/cli-and-tools.md`. Roadmap task M0.6 will add
//! `cargo xtask ci`, and tasks M0.7, M3.8, M4.5, and M8.2 the other commands.

// Printing is this binary's job ("Workspace layout" in `docs/01-architecture.md`).
#![allow(clippy::print_stdout, clippy::print_stderr)]

fn main() {}
