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

//! `softshelldb` will be the crate applications depend on. It will open databases, own the catalog
//! of keyspaces, collections, indexes, and graphs, and run transactions across the three data
//! models.
//!
//! Its design is in `docs/subsystems/facade.md`. Roadmap tasks M5.4, M5.5, M6.6, and M7.4 will
//! build it.
