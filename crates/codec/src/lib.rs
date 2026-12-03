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

//! `softshell-codec` will hold the byte and text formats the engine reads and writes: the `Value`
//! model, JSON and JSONC, SDOC documents, keycode (keys whose byte order is their value order),
//! SLZ block compression, record framing, and conversions between Rust types and `Value`. It will
//! do no I/O.
//!
//! Its design is in `docs/subsystems/codec.md`. Roadmap task M0.5 will port the value model and
//! JSON, and tasks M2.1–M2.5 will build the binary formats and the conversions.
