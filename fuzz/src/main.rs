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

//! `softshell-fuzz` will be softshellDB's own fuzzer: a driver and a table of targets, each of
//! which feeds mutated input to one decoder.
//!
//! Its design is in "The fuzzer" in `docs/subsystems/cli-and-tools.md`. Roadmap task M0.7 will
//! build the driver, and each decoder's task will add its target.

// Printing is this binary's job ("Workspace layout" in `docs/01-architecture.md`).
#![allow(clippy::print_stdout, clippy::print_stderr)]

fn main() {}
