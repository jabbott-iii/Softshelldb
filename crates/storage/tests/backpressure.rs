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

//! Backpressure through the public API: commits slow down and stop while a
//! held compaction lets level 0 grow, or a held flush lets the memtables
//! waiting for it pile up, then resume once the work catches up; a stall
//! past `stall_timeout`, a halt during a stall, and the cases where no rule
//! applies.
//!
//! Every commit here is under `SyncPolicy::Never`, so the only syncs are
//! those of switches, flushes, and compactions, and `FaultVfs::hold_sync`
//! can count its way to the one it holds.

use std::io;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use softshell_core::limits::Limits;
use softshell_core::log::{self, Entry, Level};
use softshell_platform::fault::{DirProfile, FaultVfs, SyncHold};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::OpKind;
use softshell_storage::batch::WriteBatch;
use softshell_storage::commit::SyncPolicy;
use softshell_storage::compaction::BackgroundMode;
use softshell_storage::db::{Storage, StorageOptions, StorageStats};
use softshell_storage::error::StorageError;
use softshell_storage::iter::KeyRange;
use softshell_storage::key::Sequence;

/// How long a test waits for another thread before it fails.
const WAIT: Duration = Duration::from_secs(10);

fn dir() -> &'static Path {
    Path::new("db")
}

fn count(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).expect("the tests count from 1")
}

fn fault_vfs() -> Arc<FaultVfs> {
    Arc::new(FaultVfs::new(MemVfs::new(), DirProfile::Unix))
}

fn open(vfs: &Arc<FaultVfs>, options: StorageOptions) -> Arc<Storage> {
    Arc::new(Storage::open(vfs.clone(), dir(), options).expect("the database opens"))
}

/// Background threads, one of them compacting, a level-0 trigger of 2, a
/// slowdown at 3 files and a stop at 4, and memtables large enough that
/// only `flush` switches them.
fn level0_options() -> StorageOptions {
    let mut options = StorageOptions::default();
    options.background = BackgroundMode::Threads;
    options.compaction_threads = count(1);
    options.l0_compaction_trigger = count(2);
    options.l0_slowdown = count(3);
    options.l0_stop = count(4);
    options
}

/// Commits `pairs` as one batch under `SyncPolicy::Never`.
fn commit(storage: &Storage, pairs: &[(&str, &str)]) -> Result<Sequence, StorageError> {
    let mut batch = WriteBatch::new(1 << 20, &Limits::default());
    for (key, value) in pairs {
        batch
            .put(key.as_bytes(), value.as_bytes())
            .expect("short keys and values fit the default limits");
    }
    storage.write(batch, SyncPolicy::Never)
}

/// Commits `a` and `z`, both set to `n`, then flushes them to a level-0
/// file. Every such file spans `a` to `z`, so every level-0 compaction
/// takes all of level 0.
fn flush_file(storage: &Storage, n: usize) {
    let n = n.to_string();
    commit(storage, &[("a", &n), ("z", &n)]).expect("the commit succeeds");
    storage.flush().expect("the flush succeeds");
}

/// Flushes the second level-0 file, which makes a compaction due under
/// [`level0_options`], and holds that compaction at its first sync, its
/// new SST file's, so it keeps both files busy until the hold is released.
/// With `fail`, the held sync fails once released.
fn hold_compaction(vfs: &FaultVfs, storage: &Arc<Storage>, fail: bool) -> SyncHold {
    // The flush syncs the WAL segment it switches from, its SST file, and
    // the manifest; the compaction it makes due syncs fourth.
    let hold = vfs.hold_sync(4);
    if fail {
        vfs.fail_at(OpKind::SyncData, 4, io::ErrorKind::Other);
    }
    let flusher = {
        let storage = Arc::clone(storage);
        thread::spawn(move || flush_file(&storage, 2))
    };
    assert!(hold.wait_reached(WAIT), "the compaction never synced");
    // Had the hold caught one of the flush's syncs, the flush would never
    // return.
    join("the hold caught the flush, not the compaction", flusher);
    hold
}

/// Fails the test unless `done` holds within [`WAIT`].
fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now()
        .checked_add(WAIT)
        .expect("10 s from now fits an Instant");
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Joins `thread`, failing the test instead of hanging if it hasn't
/// returned within [`WAIT`].
fn join<T>(what: &str, thread: JoinHandle<T>) -> T {
    wait_for(what, || thread.is_finished());
    thread.join().expect("the thread doesn't panic")
}

/// Commits `key` = `value` on a thread of its own, and returns what the
/// commit returned, with the `info` lines it logged.
fn commit_on_a_thread(
    storage: &Arc<Storage>,
    key: &'static str,
    value: &'static str,
) -> JoinHandle<(Result<Sequence, StorageError>, Vec<String>)> {
    let storage = Arc::clone(storage);
    thread::spawn(move || {
        let (result, entries) = log::capture(|| commit(&storage, &[(key, value)]));
        (result, info(entries))
    })
}

/// The messages of the `info` records in `entries`.
fn info(entries: Vec<Entry>) -> Vec<String> {
    entries
        .into_iter()
        .filter(|entry| entry.level == Level::Info)
        .map(|entry| entry.message)
        .collect()
}

/// Checks that `line` says a stall ended after some milliseconds, then
/// `ending`.
fn assert_stall_end(line: &str, starting: &str, ending: &str) {
    let rest = line
        .strip_prefix(starting)
        .and_then(|rest| rest.strip_suffix(ending))
        .unwrap_or_else(|| panic!("{line:?} isn't {starting:?}, a number, then {ending:?}"));
    assert!(
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()),
        "{line:?} has no whole number of milliseconds"
    );
}

fn value(storage: &Storage, key: &str) -> Option<String> {
    storage
        .get(key.as_bytes(), &storage.snapshot())
        .expect("the read succeeds")
        .map(|value| String::from_utf8(value).expect("the tests write UTF-8 values"))
}

/// The backpressure counters of `stats`: slowed commits, compaction
/// stalls, flush stalls, and the time stalls and slowdowns took.
fn backpressure(stats: &StorageStats) -> (u64, u64, u64, Duration) {
    (
        stats.slowed_commits,
        stats.compaction_stalls,
        stats.flush_stalls,
        stats.stall_time,
    )
}

/// The backpressure counters while nothing has held a commit back.
const NONE_HELD_BACK: (u64, u64, u64, Duration) = (0, 0, 0, Duration::ZERO);

#[test]
fn commits_slow_down_then_stop_as_level_0_grows_and_resume_once_compaction_catches_up() {
    let vfs = fault_vfs();
    let storage = open(&vfs, level0_options());
    flush_file(&storage, 1);
    let hold = hold_compaction(&vfs, &storage, false);

    // Below `l0_slowdown`, nothing holds a commit back.
    flush_file(&storage, 3);
    assert_eq!(backpressure(&storage.stats()), NONE_HELD_BACK);

    // At `l0_slowdown`, 3 files, each commit waits 1 ms.
    let started = Instant::now();
    let (written, entries) = log::capture(|| commit(&storage, &[("m", "slow")]));
    let waited = started.elapsed();
    written.expect("a slowed commit succeeds");
    assert!(waited >= Duration::from_millis(1), "it waited {waited:?}");
    assert_eq!(
        info(entries),
        [
            "commits slow down by 1 ms each until compaction brings the level-0 file count, 3, below l0_slowdown, 3"
        ]
    );
    let stats = storage.stats();
    assert_eq!(
        (
            stats.slowed_commits,
            stats.compaction_stalls,
            stats.flush_stalls
        ),
        (1, 0, 0)
    );
    assert!(stats.stall_time >= Duration::from_millis(1), "{stats:?}");

    // At `l0_stop`, 4 files, a commit waits for compaction, and writes
    // nothing meanwhile.
    storage.flush().expect("a flush isn't held back");
    let before = storage.writer_view().sequence();
    let writer = commit_on_a_thread(&storage, "m", "stopped");
    wait_for("the commit never stalled", || {
        storage.stats().compaction_stalls == 1
    });
    assert_eq!(storage.writer_view().sequence(), before);
    assert!(!writer.is_finished(), "the commit went on at l0_stop");

    // Once the compaction installs, level 0 holds 2 files or fewer, so the
    // commit goes on, and the slowdown ends with it.
    hold.release();
    let (written, lines) = join("the commit never resumed", writer);
    let last = written.expect("the commit succeeds once compaction catches up");
    assert!(last > before);
    assert_eq!(value(&storage, "m").as_deref(), Some("stopped"));
    let [start, resume, slowdown_end] = &lines[..] else {
        panic!("expected three info lines, got {lines:?}");
    };
    assert_eq!(
        start,
        "commits stall until compaction brings the level-0 file count, 4, below l0_stop, 4"
    );
    assert_stall_end(
        resume,
        "commits resume after a ",
        " ms stall for compaction",
    );
    assert_stall_end(
        slowdown_end,
        "commits no longer slow down, after ",
        " ms: the level-0 file count is below l0_slowdown, 3",
    );
    let stats = storage.stats();
    assert_eq!(
        (
            stats.slowed_commits,
            stats.compaction_stalls,
            stats.flush_stalls
        ),
        (1, 1, 0)
    );

    // Later commits go on with nothing holding them back.
    commit(&storage, &[("m", "after")]).expect("the commit succeeds");
    assert_eq!(storage.stats().slowed_commits, 1);
}

#[test]
fn a_switch_waits_for_a_flush_once_max_immutable_memtables_wait() {
    let vfs = fault_vfs();
    // Every commit after the first switches memtables, and no compaction
    // runs, so the only syncs are the switches' and the flushes'.
    let mut options = StorageOptions::default();
    options.background = BackgroundMode::Threads;
    options.memtable_bytes = 0;
    options.l0_compaction_trigger = NonZeroUsize::MAX;
    assert_eq!(options.max_immutable_memtables, count(2));
    let storage = open(&vfs, options);
    commit(&storage, &[("a", "1")]).expect("the commit succeeds");
    // The next commit's switch syncs the WAL segment it leaves, then the
    // flush thread syncs the full memtable's SST file.
    let hold = vfs.hold_sync(2);
    commit(&storage, &[("b", "2")]).expect("the commit succeeds");
    assert!(hold.wait_reached(WAIT), "the flush never synced its file");

    // One memtable waits for the held flush, so a second may queue.
    commit(&storage, &[("c", "3")]).expect("a second memtable may wait");
    assert_eq!(backpressure(&storage.stats()), NONE_HELD_BACK);

    // Two wait, so the next switch waits, and nothing is written meanwhile.
    let before = storage.writer_view().sequence();
    let writer = commit_on_a_thread(&storage, "d", "4");
    wait_for("the commit never stalled", || {
        storage.stats().flush_stalls == 1
    });
    assert_eq!(storage.writer_view().sequence(), before);
    assert!(!writer.is_finished(), "a third memtable was queued");

    hold.release();
    let (written, lines) = join("the commit never resumed", writer);
    written.expect("the commit succeeds once a flush catches up");
    let [start, resume] = &lines[..] else {
        panic!("expected two info lines, got {lines:?}");
    };
    assert_eq!(
        start,
        "commits stall until a flush brings the memtables waiting for the flush thread, 2, below max_immutable_memtables, 2"
    );
    assert_stall_end(resume, "commits resume after a ", " ms stall for a flush");
    let stats = storage.stats();
    assert_eq!(
        (
            stats.slowed_commits,
            stats.compaction_stalls,
            stats.flush_stalls
        ),
        (0, 0, 1)
    );

    storage.flush().expect("the flush succeeds");
    for (key, expected) in [("a", "1"), ("b", "2"), ("c", "3"), ("d", "4")] {
        assert_eq!(value(&storage, key).as_deref(), Some(expected), "{key}");
    }
}

#[test]
fn a_stall_past_stall_timeout_returns_stalled_and_writes_nothing() {
    let vfs = fault_vfs();
    let timeout = Duration::from_millis(100);
    let mut options = level0_options();
    options.stall_timeout = Some(timeout);
    let storage = open(&vfs, options);
    flush_file(&storage, 1);
    let hold = hold_compaction(&vfs, &storage, false);
    flush_file(&storage, 3);
    flush_file(&storage, 4);

    let before = storage.writer_view().sequence();
    let started = Instant::now();
    let (written, entries) = log::capture(|| commit(&storage, &[("m", "late")]));
    let waited = started.elapsed();
    assert!(matches!(written, Err(StorageError::Stalled)), "{written:?}");
    assert!(waited >= timeout, "it gave up after {waited:?}");
    assert_eq!(storage.writer_view().sequence(), before);
    assert_eq!(value(&storage, "m"), None);
    let lines = info(entries);
    let [start, end] = &lines[..] else {
        panic!("expected two info lines, got {lines:?}");
    };
    assert_eq!(
        start,
        "commits stall until compaction brings the level-0 file count, 4, below l0_stop, 4"
    );
    assert_stall_end(
        end,
        "a commit stopped waiting after a ",
        &format!(" ms stall for compaction: {}", StorageError::Stalled),
    );
    let stats = storage.stats();
    assert_eq!(stats.compaction_stalls, 1);
    assert!(stats.stall_time >= timeout, "{stats:?}");

    // Writes aren't halted: once compaction empties level 0, commits go on.
    hold.release();
    storage
        .compact_range(KeyRange::all())
        .expect("the compaction succeeds");
    commit(&storage, &[("m", "on time")]).expect("the commit succeeds");
    assert_eq!(value(&storage, "m").as_deref(), Some("on time"));
}

#[test]
fn a_stalled_commit_returns_halted_when_writes_halt_meanwhile() {
    let vfs = fault_vfs();
    let storage = open(&vfs, level0_options());
    flush_file(&storage, 1);
    let hold = hold_compaction(&vfs, &storage, true);
    flush_file(&storage, 3);
    flush_file(&storage, 4);

    let before = storage.writer_view().sequence();
    let writer = commit_on_a_thread(&storage, "m", "never");
    wait_for("the commit never stalled", || {
        storage.stats().compaction_stalls == 1
    });

    // The held sync fails, so the compaction halts writes.
    hold.release();
    let (written, lines) = join("the stalled commit never woke", writer);
    assert!(matches!(written, Err(StorageError::Halted)), "{written:?}");
    assert_eq!(storage.writer_view().sequence(), before);
    let [_, end] = &lines[..] else {
        panic!("expected two info lines, got {lines:?}");
    };
    assert_stall_end(
        end,
        "a commit stopped waiting after a ",
        &format!(" ms stall for compaction: {}", StorageError::Halted),
    );
    assert!(matches!(
        commit(&storage, &[("m", "later")]),
        Err(StorageError::Halted)
    ));
}

#[test]
fn level_0_thresholds_below_the_trigger_act_as_the_trigger() {
    let vfs = fault_vfs();
    let mut options = level0_options();
    options.l0_compaction_trigger = count(3);
    options.l0_slowdown = count(1);
    options.l0_stop = count(1);
    let storage = open(&vfs, options);
    // Two files, then a commit: under the trigger, no compaction is due, so
    // a stop would never end. A thread runs them, so a stop fails the test
    // instead of hanging it.
    let writer = {
        let storage = Arc::clone(&storage);
        thread::spawn(move || {
            log::capture(|| {
                flush_file(&storage, 1);
                flush_file(&storage, 2);
                commit(&storage, &[("m", "kept")])
            })
        })
    };
    let (written, entries) = join("a commit stopped below the trigger", writer);
    written.expect("the commit succeeds");
    assert_eq!(info(entries), Vec::<String>::new());
    assert_eq!(backpressure(&storage.stats()), NONE_HELD_BACK);
}

#[test]
fn inline_commits_are_never_held_back() {
    let vfs = fault_vfs();
    // Three level-0 files, written with compaction held off.
    let mut held_off = level0_options();
    held_off.l0_compaction_trigger = NonZeroUsize::MAX;
    let storage = open(&vfs, held_off);
    for n in 1..=3 {
        flush_file(&storage, n);
    }
    drop(storage);

    // Under `Inline`, each rule is at its smallest, and none applies: the
    // first commit compacts level 0 itself, after it is written.
    let mut inline = StorageOptions::default();
    inline.background = BackgroundMode::Inline;
    inline.memtable_bytes = 0;
    inline.max_immutable_memtables = count(1);
    inline.l0_compaction_trigger = count(1);
    inline.l0_slowdown = count(1);
    inline.l0_stop = count(1);
    inline.stall_timeout = Some(Duration::ZERO);
    let storage = open(&vfs, inline);
    let writer = {
        let storage = Arc::clone(&storage);
        thread::spawn(move || {
            for (key, value) in [("m", "1"), ("n", "2"), ("o", "3")] {
                commit(&storage, &[(key, value)])?;
            }
            Ok::<(), StorageError>(())
        })
    };
    join("an inline commit stopped", writer).expect("every commit succeeds");
    assert_eq!(backpressure(&storage.stats()), NONE_HELD_BACK);
    assert_eq!(value(&storage, "a").as_deref(), Some("3"));
    assert_eq!(value(&storage, "o").as_deref(), Some("3"));
}
