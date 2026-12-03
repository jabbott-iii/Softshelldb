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

//! `softshell-platform` will be the only crate that touches files and the operating system: the
//! `Vfs` trait (a virtual filesystem: the file operations the storage engine needs), its
//! implementations over the real filesystem, in memory, and with injected faults, and OS-seeded
//! randomness. All of the workspace's OS-specific code will live here.
//!
//! Its design is in `docs/subsystems/platform.md`, and what each OS guarantees in
//! `docs/03-platforms.md`. Roadmap tasks M1.1–M1.5 will build it.
