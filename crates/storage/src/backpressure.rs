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

//! Backpressure: the rules that slow or stop commits while the flush thread
//! or the compaction threads fall behind, so that level 0 and the memtables
//! waiting for a flush can't grow without bound.
//!
//! Under [`BackgroundMode::Threads`](crate::compaction::BackgroundMode::Threads),
//! a commit applies the rules under the commit queue's lock, before it
//! writes anything (the `commit` module):
//!
//! - While level 0 holds `l0_stop` files or more, it waits until compaction
//!   brings the count below `l0_stop`.
//! - While level 0 then holds `l0_slowdown` files or more, it waits 1 ms.
//! - When it must switch memtables while `max_immutable_memtables` already
//!   wait for the flush thread, it waits until one is flushed.
//!
//! Because a commit waits with the queue's lock held, the commits behind it
//! wait too: one stall holds back every writer, and the delays add up
//! rather than overlap. Under
//! [`BackgroundMode::Inline`](crate::compaction::BackgroundMode::Inline) no
//! rule applies, because each commit runs the flushes and compactions that
//! are due before it returns, and no other thread would end a wait.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

#[cfg(test)]
mod tests;

use std::time::Duration;

use softshell_core::error::Chain;
use softshell_core::log;

use crate::db::StorageOptions;
use crate::error::StorageError;

/// How long a commit waits while level 0 holds `l0_slowdown` files or more.
pub(crate) const SLOWDOWN: Duration = Duration::from_millis(1);

/// The thresholds that [`StorageOptions`] sets, as the commit path applies
/// them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rules {
    /// The level-0 file count at which each commit waits [`SLOWDOWN`].
    pub(crate) l0_slowdown: usize,
    /// The level-0 file count at which commits wait for compaction.
    pub(crate) l0_stop: usize,
    /// The memtables that may wait for the flush thread before a switch
    /// waits for a flush.
    pub(crate) max_immutables: usize,
    /// How long a commit may wait before it returns
    /// [`StorageError::Stalled`], if there is a limit.
    pub(crate) timeout: Option<Duration>,
}

impl Rules {
    /// The rules `options` set. A level-0 threshold below
    /// `l0_compaction_trigger` acts as the trigger: level 0 isn't compacted
    /// while it holds fewer files, so a stop there would never end, and a
    /// slowdown would wait for nothing.
    pub(crate) fn from_options(options: &StorageOptions) -> Self {
        let trigger = options.l0_compaction_trigger.get();
        Self {
            l0_slowdown: options.l0_slowdown.get().max(trigger),
            l0_stop: options.l0_stop.get().max(trigger),
            max_immutables: options.max_immutable_memtables.get(),
            timeout: options.stall_timeout,
        }
    }
}

/// What a stalled commit waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    /// Compaction, to bring level 0 below `l0_stop` files.
    Compaction,
    /// The flush thread, to bring the memtables waiting for it below
    /// `max_immutable_memtables`.
    Flush,
}

impl Cause {
    /// What the commit waits for, as the log lines name it.
    const fn waits_for(self) -> &'static str {
        match self {
            Self::Compaction => "compaction",
            Self::Flush => "a flush",
        }
    }
}

/// One commit's stall: what it waits for, the count it found, and the
/// threshold that count reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stall {
    pub(crate) cause: Cause,
    /// The level-0 files, or the memtables waiting for the flush thread.
    pub(crate) found: usize,
    /// `l0_stop`, or `max_immutable_memtables`.
    pub(crate) limit: usize,
}

impl Stall {
    /// Logs, at `info`, that the stall starts, and why.
    pub(crate) fn log_start(&self) {
        let Self {
            cause,
            found,
            limit,
        } = *self;
        match cause {
            Cause::Compaction => log::info!(
                "commits stall until compaction brings the level-0 file count, {found}, below l0_stop, {limit}"
            ),
            Cause::Flush => log::info!(
                "commits stall until a flush brings the memtables waiting for the flush thread, {found}, below max_immutable_memtables, {limit}"
            ),
        }
    }

    /// Logs, at `info`, that the stall ended after `waited`, with
    /// `outcome`: the commit goes on, or returns the error.
    pub(crate) fn log_end<T>(&self, outcome: &Result<T, StorageError>, waited: Duration) {
        let ms = waited.as_millis();
        let what = self.cause.waits_for();
        match outcome {
            Ok(_) => log::info!("commits resume after a {ms} ms stall for {what}"),
            Err(error) => log::info!(
                "a commit stopped waiting after a {ms} ms stall for {what}: {}",
                Chain::new(error)
            ),
        }
    }
}

/// Logs, at `info`, that commits start to wait [`SLOWDOWN`] each, because
/// level 0 holds `files` files, at least `l0_slowdown`.
pub(crate) fn log_slowdown_start(files: usize, l0_slowdown: usize) {
    log::info!(
        "commits slow down by 1 ms each until compaction brings the level-0 file count, {files}, below l0_slowdown, {l0_slowdown}"
    );
}

/// Logs, at `info`, that commits stopped waiting [`SLOWDOWN`] each, after
/// a slowdown that lasted `lasted`.
pub(crate) fn log_slowdown_end(lasted: Duration, l0_slowdown: usize) {
    log::info!(
        "commits no longer slow down, after {} ms: the level-0 file count is below l0_slowdown, {l0_slowdown}",
        lasted.as_millis()
    );
}
