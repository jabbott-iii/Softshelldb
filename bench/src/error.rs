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

//! Why a benchmark could not run. A missed budget is a
//! [`Verdict`](crate::budgets::Verdict), not an error.

use std::error::Error;
use std::fmt;
use std::io;

use softshell_storage::error::StorageError;

/// A workload that could not run to the end.
///
/// `Display` describes this layer only; the cause is the
/// [`source`](Error::source), and `main` prints the whole chain.
#[derive(Debug)]
pub(crate) enum BenchError {
    /// A file or directory operation of the harness failed.
    Io {
        /// What was being done, such as "creating target/bench/work".
        doing: String,
        /// The cause.
        source: io::Error,
    },
    /// The storage engine returned an error.
    Storage {
        /// What was being done, such as "opening the database".
        doing: String,
        /// The cause.
        source: StorageError,
    },
    /// The workload saw what it never should, such as a key it wrote
    /// reading as missing: a bug in the engine or in the workload.
    Broken(&'static str),
}

impl BenchError {
    /// A closure for `map_err` that wraps a [`StorageError`] with what was
    /// being done.
    pub(crate) fn storage(doing: &str) -> impl FnOnce(StorageError) -> Self + '_ {
        move |source| Self::Storage {
            doing: doing.to_owned(),
            source,
        }
    }

    /// A closure for `map_err` that wraps an [`io::Error`] with what was
    /// being done.
    pub(crate) fn io(doing: impl Into<String>) -> impl FnOnce(io::Error) -> Self {
        let doing = doing.into();
        move |source| Self::Io { doing, source }
    }
}

impl fmt::Display for BenchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { doing, .. } | Self::Storage { doing, .. } => f.write_str(doing),
            Self::Broken(what) => f.write_str(what),
        }
    }
}

impl Error for BenchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Storage { source, .. } => Some(source),
            Self::Broken(_) => None,
        }
    }
}
