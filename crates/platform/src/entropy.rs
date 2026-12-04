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

//! [`OsEntropy`], random bytes from the operating system, for the random
//! part of IDs and for a database's identity.
//!
//! It is a module of its own because it is the one piece of this crate that
//! isn't about files, though on Linux it reads one. This module is compiled
//! on Linux only. Roadmap task M1.3 adds macOS and M1.4 adds Windows, as
//! "OS-seeded randomness" in `docs/subsystems/platform.md` describes.

use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use softshell_core::id::{Entropy, EntropyError};

/// Random bytes from the operating system, read from `/dev/urandom`.
///
/// It is the [`Entropy`] source the database gives its
/// [`IdGenerator`](softshell_core::id::IdGenerator), so the random part of
/// each [`Id`](softshell_core::id::Id), and the database's `IDENTITY`,
/// differ from one run, and one machine, to the next. Tests use a seeded
/// [`Pcg32`](softshell_core::rng::Pcg32) instead, so they issue the same
/// IDs every time.
///
/// Never use it to make a key, a token, a password, or any other secret.
/// IDs need to be unpredictable enough not to collide, not secret, and the
/// Windows source that roadmap task M1.4 builds hashes a counter rather
/// than reading a generator made for secrets.
///
/// Each [`fill`](Entropy::fill) opens `/dev/urandom` and reads the bytes it
/// asks for, so an `OsEntropy` holds no open file. Available on Linux only:
/// roadmap task M1.3 adds macOS and M1.4 adds Windows.
///
/// ```
/// use softshell_core::id::Entropy;
/// use softshell_platform::entropy::OsEntropy;
///
/// let mut entropy = OsEntropy::new();
/// let mut first = [0; 16];
/// let mut second = [0; 16];
/// entropy.fill(&mut first)?;
/// entropy.fill(&mut second)?;
/// assert_ne!(first, second);
/// # Ok::<(), softshell_core::id::EntropyError>(())
/// ```
#[derive(Clone)]
pub struct OsEntropy {
    /// The file the bytes come from: `/dev/urandom`, except in this
    /// module's tests, which name a file whose bytes they know.
    source: PathBuf,
}

impl OsEntropy {
    /// The operating system's random source.
    #[must_use]
    pub fn new() -> Self {
        Self::from_source(Path::new("/dev/urandom"))
    }

    fn from_source(source: &Path) -> Self {
        Self {
            source: source.to_path_buf(),
        }
    }
}

impl Default for OsEntropy {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for OsEntropy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OsEntropy").finish_non_exhaustive()
    }
}

impl Entropy for OsEntropy {
    /// Fills `buf` with bytes read from `/dev/urandom`. An empty `buf` reads
    /// nothing.
    ///
    /// # Errors
    ///
    /// An [`EntropyError`] whose source names the file and keeps the OS's
    /// error, if the file can't be opened or ends before `buf` is full.
    fn fill(&mut self, buf: &mut [u8]) -> Result<(), EntropyError> {
        if buf.is_empty() {
            return Ok(());
        }
        File::open(&self.source)
            .and_then(|mut file| file.read_exact(buf))
            .map_err(|cause| {
                EntropyError::new(SourceError {
                    path: self.source.clone(),
                    cause,
                })
            })
    }
}

/// Reading the random source failed. It names the file, and keeps the OS's
/// error as its source.
#[derive(Debug)]
struct SourceError {
    path: PathBuf,
    cause: io::Error,
}

impl fmt::Display for SourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "failed to read random bytes from {}",
            self.path.display()
        )
    }
}

impl Error for SourceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.cause)
    }
}

#[cfg(test)]
mod tests {
    use softshell_core::clock::{ManualClock, Timestamp};
    use softshell_core::id::IdGenerator;

    use super::*;

    /// This crate's copy of the Apache License: a file whose bytes the
    /// tests can read for themselves.
    const LICENSE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/LICENSE");

    /// The error `fill` gave for a request of `len` bytes from `source`:
    /// its message, its source's message, and the OS error's kind.
    fn fill_error(source: &str, len: usize) -> (String, String, io::ErrorKind) {
        let mut buf = vec![0; len];
        let err = OsEntropy::from_source(Path::new(source))
            .fill(&mut buf)
            .expect_err("the fill fails");
        let cause = err.source().expect("the source error");
        let os_error = cause
            .source()
            .and_then(|e| e.downcast_ref::<io::Error>())
            .expect("the OS error");
        (err.to_string(), cause.to_string(), os_error.kind())
    }

    #[test]
    fn two_draws_differ() {
        let mut entropy = OsEntropy::new();
        let (mut first, mut second) = ([0; 16], [0; 16]);
        entropy.fill(&mut first).expect("draw once");
        entropy.fill(&mut second).expect("draw again");
        // Two 128-bit draws match by chance with probability 2^-128.
        assert_ne!(first, second);
    }

    #[test]
    fn fill_copies_the_sources_bytes() {
        let want = std::fs::read(LICENSE).expect("read the license");
        let mut buf = [0; 100];
        OsEntropy::from_source(Path::new(LICENSE))
            .fill(&mut buf)
            .expect("fill from the license");
        assert_eq!(buf[..], want[..100]);
    }

    #[test]
    fn an_empty_request_reads_nothing() {
        OsEntropy::from_source(Path::new("/nonexistent/softshell-entropy"))
            .fill(&mut [])
            .expect("an empty fill needs no source");
    }

    #[test]
    fn a_missing_source_fails_with_its_path() {
        assert_eq!(
            fill_error("/nonexistent/softshell-entropy", 1),
            (
                "the random source failed".to_owned(),
                "failed to read random bytes from /nonexistent/softshell-entropy".to_owned(),
                io::ErrorKind::NotFound
            )
        );
    }

    #[test]
    fn a_source_that_ends_early_fails() {
        assert_eq!(
            fill_error("/dev/null", 16),
            (
                "the random source failed".to_owned(),
                "failed to read random bytes from /dev/null".to_owned(),
                io::ErrorKind::UnexpectedEof
            )
        );
    }

    #[test]
    fn two_generators_at_the_same_moment_issue_different_ids() {
        let clock = ManualClock::new(Timestamp::from_nanos(1_764_806_400_000_000_000));
        let first = IdGenerator::new(&clock, OsEntropy::new())
            .next_id()
            .expect("issue an id");
        let second = IdGenerator::new(&clock, OsEntropy::new())
            .next_id()
            .expect("issue an id");
        assert_eq!(first.millis(), second.millis());
        assert_ne!(first, second);
    }

    #[test]
    fn debug_shows_no_fields() {
        assert_eq!(format!("{:?}", OsEntropy::new()), "OsEntropy { .. }");
    }
}
