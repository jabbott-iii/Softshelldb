# 04 — Quality: tests, checks, and CI

A database earns trust by not losing data. softshellDB writes its own storage engine, codecs, and
test tools, so its tests do the job that a widely used library would otherwise do. How strict
each test must be is in [`.claude/rules/testing.md`](../.claude/rules/testing.md): no test is
weakened to make it pass, every assertion checks an exact result, and every decoder is fuzzed.
This document lists the project's own test layers, tools, and checks, and the task that builds
each one; the ticks in [`roadmap.md`](roadmap.md) say which of those tasks are done.

## Test layers

| Layer | Where | Runs in | What it catches | Task |
| :- | :- | :- | :- | :- |
| Unit tests | `#[cfg(test)] mod tests` beside the code | `cargo test`, every OS | Logic errors in codecs, iterators, planners, and traversals | Every task |
| Property tests | `softshell_core::testing::check` | `cargo test` | Round trips and ordering laws, such as `decode(encode(v)) == v` and keycode order matching value order | M0.4, then each format's task |
| Model-based tests | Each crate's `tests/`, such as `model_random_ops` in storage and `graph_matches_model` in graph | `cargo test` | The engine, a data model, or the catalog drifting from a `BTreeMap` reference under random operations and reopens | M3.2, M3.6, M3.7, M5.2, M6.3, M7.1 |
| Crash-point tests | `crates/storage/tests/crash_points.rs` and `crates/softshelldb/tests/crash.rs` | `cargo test` (sampled); `cargo xtask crash --exhaustive` (every point) | A lost or partial commit after a crash at any sync point | M3.7, M7.4 |
| Process-kill tests | `cargo xtask crash` | Linux CI, time-boxed; every OS before a release | Real crashes: the OS page cache, file handles, and locks | M3.8 |
| Fault-injection tests | `FaultVfs` error schedules | `cargo test` | I/O errors, a full disk, short writes, and failed syncs turning into panics or silent success | M1.5, M3.7 |
| Corruption tests | `corruption` in `crates/storage/tests/` | `cargo test` | A flipped bit anywhere in a file going undetected | M3.7 |
| Isolation tests | `crates/txn/tests/history.rs` | `cargo test` | A read transaction seeing anything but one committed state | M5.2 |
| Format fixture tests | `tests/fixtures/<format>/v<N>/`, read by each format's tests | `cargo test` | A new version failing to read files an old version wrote | M2.1–M2.4, M3.1, M3.4, M3.5 |
| Operation-count tests | `op_counts` in the `tests/` of storage, documents, and graph | `cargo test`; storage's `memtable_insert_allocations` only with `--features dev` | A slower algorithm: more blocks read per lookup, more keys scanned per query | M4.3, M6.5, M7.2 |
| End-to-end tests | `crates/cli/tests/` | `cargo test` | Mistakes in how the parts fit, by running the built `softshell` binary with real arguments | M4.6, M6.7, M7.5 |
| Fuzz smoke | `cargo xtask fuzz-smoke` over the targets in `fuzz/` | CI, time-boxed | Panics and hangs in every decoder, and wrong answers where a target can check its own | M0.7, then each decoder's task |
| Benchmarks | `softshell-bench` through `cargo xtask bench` | The reference machine | A missed budget in `docs/00-overview.md` | M4.5, M5.3, M6.5, M7.2 |
| Soak | `cargo xtask soak` | Before each release | Memory growth, leaked file handles, and compaction falling behind | M8.2 |

## The project's own test tools

ADR-0018 (our own test tools) explains why each of these is written here rather than taken from a
third-party crate. Their designs are in
[`docs/subsystems/core.md`](subsystems/core.md) (the property-test harness),
[`docs/subsystems/platform.md`](subsystems/platform.md) (`FaultVfs`), and
[`docs/subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) (the fuzzer, crash runs, and
benchmarks).

- **Property tests.** `softshell_core::testing::check` runs a property over generated inputs
  from a seeded PCG32, shrinks a failing input to a small one, and prints the seed, so the failure
  replays exactly.
- **`FaultVfs`.** It wraps another `Vfs`, records every write and sync, and on a simulated crash
  keeps only synced data, optionally tearing the last write. It also injects errors at chosen
  calls.
- **Crash runs.** `cargo xtask crash` runs a workload in child processes, kills each at a random
  moment, reopens the database, and checks that every acknowledged commit is there and nothing
  else is.
- **Fuzz smoke.** Each target in `fuzz/` feeds mutated seeds to one decoder under a time budget
  and a hang watchdog. A failing input is saved under `fuzz/crashes/`, which Git ignores, and a
  minimized copy joins `fuzz/corpus/<target>/` as a regression seed.
- **Benchmarks.** Workloads in `bench/` report medians over repeated runs. `cargo xtask bench
  --check` fails when a budget is missed; it is meaningful only on the reference machine, so CI
  runs the operation-count tests instead.

## Determinism

- Every random choice in a test comes from a seed that the test prints on failure.
- Time comes from an injected `Clock`, never from `SystemTime::now()` inside a test.
- Tests use no network and no shared directory; each makes its own temporary directory or uses
  `MemVfs`.
- Iteration order that reaches output or an assertion comes from a `BTreeMap` or a sort.

## Guardrail checks

`cargo xtask ci` runs nine checks, each listed with the task that builds it. It runs every check
even after one fails and names the failed ones at the end.

| Check | Fails when | Task |
| :- | :- | :- |
| `fmt` | `cargo fmt --all --check` finds unformatted code | M0.6 |
| `clippy` | `cargo clippy --workspace --all-targets --offline --locked -- -D warnings` warns, or the same with `--features dev`, run when a member declares `dev` | M0.6; `--features dev` since M4.3 |
| `test` | `cargo test --workspace --offline --locked` fails, or the same with `--features dev`, run when a member declares `dev` | M0.6; `--features dev` since M4.3 |
| `doc` | `cargo doc --workspace --no-deps --offline --locked` warns, with `RUSTDOCFLAGS="-D warnings"`, or the same with `--features dev`, run when a member declares `dev` | M0.6; `--features dev` since M4.3 |
| `deps` | `Cargo.lock` or a manifest names a package from outside the workspace (ADR-0002) | M0.6 |
| `layers` | A crate depends on a workspace crate its row of the dependency matrix doesn't allow (ADR-0005) | M0.6 |
| `headers` | A source file lacks the Apache-2.0 header (ADR-0004) | M0.6 |
| `unsafe` | A crate root lacks `#![forbid(unsafe_code)]`, a member lacks `[lints] workspace = true`, or the workspace's `unsafe_code` lint isn't `forbid` (ADR-0003) | M0.6 |
| `features` | `docs/features.jsonc` disagrees with the roadmap's ticks | M0.6 |

`cargo xtask <check>` runs one check alone. "`cargo xtask ci`" in
[`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) says exactly what each check reports.

## CI

M0.8 adds `.github/workflows/ci.yml`, run on every pull request and every push to `main`:

- Linux x86_64: `cargo xtask ci`, `cargo xtask fuzz-smoke` with a short budget per target, and a
  time-boxed `cargo xtask crash`.
- Linux aarch64, macOS aarch64, and Windows x86_64: `cargo xtask ci`.
- Every action comes from the `actions` organization, pinned by full commit SHA with a version
  comment. Dependabot proposes updates to the pins (`.github/dependabot.yml`).
- The workflow token is read-only, and no workflow that runs on pull requests can read a secret.
- CodeQL keeps running from `.github/workflows/codeql.yml`.

Which checks a merge requires is a GitHub setting that only the maintainer changes.

## Review checklist for storage changes

A pull request that touches `storage`, `txn`, or `platform` answers these in its description:

1. Which files are written, in what order, and when is each one synced?
2. What does a crash between each pair of steps leave on disk, and how does recovery handle it?
3. Which crash-point, corruption, or model test covers the new path?
4. Is any lock now held across I/O that it wasn't held across before?
5. Does any on-disk format change? If so, which version does it bump, and which fixtures did it
   add (ADR-0016, every format versioned)?

## Review checklist for decoders

A pull request that adds or changes a decoder of bytes from disk or from callers answers these:

1. Which `Limits` field bounds each size it reads, and is each size checked before it allocates
   (ADR-0017, limits on every input)?
2. Does the module deny `clippy::indexing_slicing` and `clippy::arithmetic_side_effects`?
3. Which fuzz target covers it, and which seeds did it add to `fuzz/corpus/<target>/`?
4. Which test feeds it empty, truncated, oversized, and deeply nested input, and checks the exact
   error each returns?
