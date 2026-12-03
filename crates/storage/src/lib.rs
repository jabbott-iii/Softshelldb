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

//! `softshell-storage` will be the storage engine: a log-structured merge tree (LSM tree) that
//! keeps ordered byte keys and values on disk, with atomic write batches, snapshots, and durable
//! commits.
//!
//! Its design is in `docs/subsystems/storage-engine.md`. Roadmap milestones M3 and M4 will build
//! it.
