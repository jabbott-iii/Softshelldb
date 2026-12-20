# Roadmap

This file lists every planned task of softshellDB, in the order to do them, with how each one is
accepted and verified. The user approved this plan, and accepted ADR-0001 through ADR-0020, on
December 2, 2026.

## How to use this file

- Work from the top down. A task is unblocked when every task in its `Depends` line is ticked and
  every decision its milestone lists is `Accepted` in [`decisions.md`](decisions.md).
- Tick a task only after its `Accept` results hold and its `Verify` commands ran and passed, as
  "Roadmap tasks" in [`CONTRIBUTING.md`](../CONTRIBUTING.md) says. In the same change, update the
  task's feature in [`features.jsonc`](features.jsonc) and the "Status" section of
  [`README.md`](../README.md).
- A milestone's exit criteria are checked by a person, not by an agent.
- Within each milestone, work moves through Linux, then macOS, then Windows. A check that needs an
  OS the session lacks stays open, with a `⏳ needs <OS>: <the remaining check>` line under the
  task, and the task stays unticked until someone runs it.
- Task IDs never change and are never reused. A new task takes the next free number in its
  milestone. A finished task's text never changes; a dated `Note:` records anything learned
  later.
- Until M0.6 builds `xtask`, the full check is the three commands in "Check commands" in
  [`.claude/rules/rust.md`](../.claude/rules/rust.md). From M0.6 on, it is `cargo xtask ci`, which
  ends with `== ci: all 9 checks passed`.

---

## M0 — Foundation and guardrails

**Goal:** a workspace that builds on every target, with the foundation crate and JSON ported from
before the reset, every guardrail check in `cargo xtask ci`, a fuzz harness, and CI on four
runners.

**Decisions:** ADR-0001 (scope), ADR-0002 (first-party dependencies only), ADR-0003 (no `unsafe`
code), ADR-0004 (license headers), ADR-0005 (layered crates), ADR-0006 (targets), ADR-0017
(limits on every input), ADR-0018 (our own test tools), and ADR-0021 (reserve the crate names on
crates.io).

- [x] **M0.1 — workspace: skeleton, toolchain, and lints**
  - Note: 2026-12-02: the user chose Rust 1.100.1 in place of the 1.99.1 that `Do` names, before
    this task was committed, so `rust-toolchain.toml` pins 1.100.1 and `rust-version` is
    `"1.100.1"` (the user's choice).
  - Note: 2026-12-02: built and verified on Linux x86_64 with rustc 1.100.1 (20ddd0171
    2026-11-25), Cargo 1.100.1, and Clippy 0.1.100. The workspace version is 0.1.0, with
    `resolver = "3"`, and `Cargo.lock` is lock-file format 4. Each crate root puts
    `#![forbid(unsafe_code)]` right after the license header, before the crate docs.
  - Note: 2026-12-02: the 13 crates are stubs with no dependency edges, so the root `Cargo.toml`
    has no `[workspace.dependencies]` table yet. It also sets `[profile.release]` and
    `[profile.xtask]` as `05-release.md` describes.
  - Note: 2026-12-02: `softshell-cli` gets no copies of `LICENSE` and `NOTICE` and doesn't set
    `publish = false`. ADR-0004 (an Apache-2.0 header on every source file) asks for the copies
    only in published crates, and `05-release.md` ships the `softshell` binary through GitHub
    Releases, not crates.io. M8.5, the release pipeline, settles whether it goes to crates.io.
  - Note: 2026-12-02: ADR-0021 (reserve the crate names on crates.io) settles that question
    early: `softshell-cli` is published too, so M0.9 gives it copies of `LICENSE` and `NOTICE`.
  - Depends: none
  - Do:
    - Create the root `Cargo.toml`, `rust-toolchain.toml` (1.99.1, with `rustfmt` and `clippy`),
      `clippy.toml`, and `.cargo/config.toml`, as "Workspace layout" in
      [`01-architecture.md`](01-architecture.md) shows, with `rust-version = "1.99.1"` and
      `unsafe_code = "forbid"`.
    - Create every package in the dependency matrix as a stub that builds: a crate root with the
      Apache-2.0 header (ADR-0004), `#![forbid(unsafe_code)]`, and a doc comment naming its spec;
      a manifest with `[lints] workspace = true` and only the edges its matrix row allows.
    - Give each library crate copies of `LICENSE` and `NOTICE`, and set `publish = false` on
      `xtask`, `softshell-bench`, and `softshell-fuzz` ([`05-release.md`](05-release.md)).
  - Accept:
    - `Cargo.lock` lists the 13 workspace packages and nothing else.
    - Every crate root starts with the header and `#![forbid(unsafe_code)]`.
  - Verify: `cargo build --workspace --all-targets --offline --locked` (expect success);
    `cargo fmt --all --check` (expect no output);
    `cargo clippy --workspace --all-targets --offline --locked -- -D warnings` (expect no
    warnings); `cargo test --workspace --offline --locked` (expect every result `ok`);
    `cargo tree --workspace --edges normal,build,dev --target all --prefix none` (expect only
    workspace packages)

- [x] **M0.9 — ci: reserve the crate names on crates.io**
  - Note: 2026-12-02: the user moved the crates.io half of the release workflow, and
    `make release`, here from M8.5, and chose to publish the 10 user-facing crates as empty 0.1.0
    crates (ADR-0021, the user's choice). It is listed after M0.1 because it is done now.
  - Note (from M0.2): 2026-12-03: the workspace version is still 0.1.0, and `make release` tags
    `HEAD`. A `v0.1.0` tag on a commit that includes M0.2 would publish `softshell-core` 0.1.0
    with code, not empty. The last commit before M0.2 is `6697bae`.
  - Note: 2026-12-06: the maintainer pushed the tag `v0.1.0` on `6697bae`. The `Release` run it
    started on December 3, 2026, 47037959486, passed both jobs, "Check the tag" and "Publish the
    crates", and the maintainer confirmed that crates.io lists the 10 crates at 0.1.0. The
    dry-run and `make release VERSION=v0.1.0 DRY_RUN=1` checks below no longer apply: `HEAD` is
    past 0.1.0, and `origin` already has the tag.
  - Depends: M0.1
  - Do:
    - Add `.github/workflows/release.yml` and the root `Makefile`, as ADR-0021 and "Release
      process" in [`05-release.md`](05-release.md) describe.
    - Give each published crate a `description`, `readme`, `keywords`, and `categories`, and a
      `README.md`, as "Crate READMEs" and "docs.rs and crates.io metadata" in
      `.claude/rules/rust.md` ask, and give `softshell-cli` copies of `LICENSE` and `NOTICE`.
  - Accept:
    - `cargo publish --workspace --dry-run --locked` packages and builds the 10 crates, and no
      others, and uploads nothing.
    - `make release VERSION=v0.1.0 DRY_RUN=1` prints the tag and push commands without running
      them.
    - crates.io lists each of the 10 crates at 0.1.0.
  - Verify: `cargo publish --workspace --dry-run --locked` (expect 10 `Uploading` lines, each
    followed by `aborting upload due to dry run`); `make release VERSION=v0.1.0 DRY_RUN=1` (expect
    two `would run:` lines); `gh run list --workflow release.yml --limit 1` (expect `completed`
    and `success`); `cargo search softshell --limit 20` (expect the 10 crates at `0.1.0`)

- [x] **M0.2 — core: bytes, varints, errors, and limits**
  - Note: 2026-12-02: the user chose to port this code from commit `0460966` (ADR-0002).
  - Note: 2026-12-03: built and verified on Linux x86_64 with rustc 1.100.1. `error.rs` and
    `bytes.rs` are the pre-reset files, unchanged. `varint.rs` differs only in
    `edge_values_round_trip_at_minimal_length`, which now expects the exact error
    (`VarintOverflow` or `VarintOverlong`, 32 bits) for a value too wide for a `u32`, not any
    error. The 29 ported tests keep their names; with the new one, 30 unit tests and 6 doc tests
    pass. `bytes` and `varint` keep their module-level
    `#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]`, as ADR-0017 (limits on
    every input) asks of decoders.
  - Note: 2026-12-03: `defaults_match_the_spec` compares the whole `Limits` value with a struct
    literal, so a field added later doesn't compile until its default is tested.
    `default_limits_let_a_maximum_document_decompress` puts the largest one-entry SST block at
    16,785,463 bytes with the defaults, and fails with the pre-reset 4 MiB limit.
  - Note: 2026-12-03: the spec's sketches now match the ported code: `VarintOverlong` and
    `VarintOverflow` carry `bits: u32`, and `check_count` takes `min_item_bytes: NonZeroUsize`.
  - Depends: M0.1
  - Do:
    - Port `error`, `bytes`, `varint`, and `limits` with their tests from commit `0460966`, as
      "Modules", "Errors", "Byte readers and varints", and "Limits" in
      [`subsystems/core.md`](subsystems/core.md) describe.
    - Drop `max_vector_dims`, add `max_traversal_depth`, `max_visited_nodes`, and `max_results`,
      and raise `max_decompressed_bytes` to 32 MiB, as the "Limits" table gives.
    - Review the ported code against `.claude/rules/rust.md` and `.claude/rules/testing.md`.
  - Accept:
    - Every ported test passes under its pre-reset name.
    - `limits::tests::default_limits_let_a_maximum_document_decompress` and
      `limits::tests::defaults_match_the_spec` pass.
  - Verify: `cargo test -p softshell-core --offline --locked` (expect every result `ok`);
    `cargo clippy -p softshell-core --all-targets --offline --locked -- -D warnings` (expect no
    warnings)

- [x] **M0.3 — core: CRC-32C, hashes, and PCG32**
  - Note: 2026-12-02: SHA-256 isn't ported; no API tokens remain in scope (ADR-0001).
  - Note: 2026-12-03: built and verified on Linux x86_64 with rustc 1.100.1. `crc32c.rs` is the
    pre-reset file, unchanged. `hash.rs` and `rng.rs` differ only in their module docs: `hash`'s
    advice on keys a caller controls now matches the spec (the standard library's randomly
    seeded `HashMap`, or a `BTreeMap`), and `rng`'s no longer names hierarchical navigable small
    world (HNSW) level assignment or API tokens, which ADR-0013 (the value model, without the
    pre-reset vector type) and ADR-0001 (scope) leave out. The 20 ported tests keep their names;
    with M0.2's, 50 unit tests and 9 doc tests pass.
  - Note: 2026-12-03: the ported `Pcg32` also has `next_f64` and `shuffle`, and `next_u32` and
    `next_u64` are `const fn`. "Checksums, hashes, and random numbers" in
    [`subsystems/core.md`](subsystems/core.md) now sketches the API as built. M0.4's `id` and
    `testing` use `Pcg32` as it is.
  - Depends: M0.2
  - Do:
    - Port `crc32c`, `hash`, and `rng` with their tests from commit `0460966`, as "Checksums,
      hashes, and random numbers" in [`subsystems/core.md`](subsystems/core.md) describes.
  - Accept:
    - `crc32c::tests::check_value` shows `crc32c(b"123456789") == 0xE306_9283`.
    - `hash::tests::fnv1a64_known_values` and `rng::tests::matches_the_reference_output` pass.
  - Verify: `cargo test -p softshell-core --offline --locked` (expect every result `ok`)

- [x] **M0.4 — core: ids, clock, civil time, logging, metrics, CLI parser, and test harness**
  - Note: 2026-12-03: built and verified on Linux x86_64 with rustc 1.100.1. `metrics.rs`,
    `check_replay.rs`, `downstream.rs`, and `log_file.rs` are the pre-reset files, unchanged. The
    others differ only in comments and lint attributes. Their docs no longer cite ADR-0013 for
    the `Timestamp` range or ADR-0020 for the fuzzer, because the reset rewrote and renumbered
    those records, and no longer name the network server or API tokens, which ADR-0001 (scope)
    leaves out. Each `#[allow(…, reason = …)]` is now `#[expect(…)]`, as
    `.claude/rules/rust.md` asks. That showed two exceptions were never needed, so
    `arithmetic_side_effects` in `civil`'s tests and `dead_code` in `tests/log_global.rs` are
    gone.
  - Note: 2026-12-03: the 67 ported unit tests and 18 integration tests keep their names. With
    M0.2's and M0.3's, 117 unit tests, 18 integration tests, and 16 doc tests pass, with
    `SOFTSHELL_SEED` unset and set to 42. "IDs and time", "Logging, metrics, and the CLI
    parser", and "The test harness" in [`subsystems/core.md`](subsystems/core.md) now note what
    the port settled.
  - Depends: M0.3
  - Do:
    - Port `id`, `clock`, `civil`, `log`, `metrics`, `cli`, and `testing`, and the integration
      tests in `crates/core/tests/` except `sha256_cavp.rs` and `vectors/`, from commit
      `0460966`, as "IDs and time", "Logging, metrics, and the CLI parser", and "The test harness"
      in [`subsystems/core.md`](subsystems/core.md) describe.
  - Accept:
    - `crates/core/tests/check_replay.rs` shows one seed replaying the same cases.
    - `id::tests::monotonic_when_the_clock_steps_back` passes.
  - Verify: `cargo test -p softshell-core --offline --locked` (expect every result `ok`);
    `SOFTSHELL_SEED=42 cargo test -p softshell-core --offline --locked` (expect every result
    `ok`)

- [x] **M0.5 — codec: `Value`, JSON, and JSONC**
  - Note: 2026-12-02: `Value::F32Vec` and the `$f32vec` JSON form aren't ported (ADR-0013).
  - Note (from M0.1): the ported `crates/codec/Cargo.toml` names its edge to `core` as
    `softshell-core.workspace = true`, which needs a `softshell-core` entry in a
    `[workspace.dependencies]` table in the root `Cargo.toml`. That table doesn't exist yet.
  - Note: 2026-12-03: built and verified on Linux x86_64 with rustc 1.100.1. The root
    `Cargo.toml` now has `[workspace.dependencies]`, holding only `softshell-core`, with
    `version = "0.1.0"` because crates.io needs a version on a path dependency. A release bumps
    it with `[workspace.package]` ("Release process" in [`05-release.md`](05-release.md)).
  - Note: 2026-12-03: apart from dropping `F32Vec`, `$f32vec`, and the `TooManyDimensions` error
    (whose limit, `max_vector_dims`, M0.2 dropped), the ported files differ only in comments and
    lint attributes. The comments cite ADR-0013 (one canonical NaN) where they cited the
    pre-reset ADR-0022, and no longer name series, the protocol, or the server, which ADR-0001
    (scope) leaves out. Each `#[allow]` is now `#[expect]`, which showed that
    `arithmetic_side_effects` was never needed in `base64`'s decode table or tests, or in
    `value`'s tests.
  - Note: 2026-12-03: `JsonErrorKind::NumberOutOfRange` is now a unit variant. Its `ty` field
    said `"f32"` only for an `$f32vec` element, so it would always have been `"f64"`. `$f32vec`
    is now an ordinary key, which `json::tests::accepts_rfc_8259` checks.
  - Note: 2026-12-03: 49 of the 50 pre-reset tests keep their names and lose only their `F32Vec`
    cases; `f32_text_matches_the_reference`, which tested only `$f32vec` text, isn't ported.
    Every pinned `f64` aggregate is unchanged. `macros::tests::the_architecture_example_builds`
    and `the_architecture_examples_build` in `tests/downstream.rs` now build the `value!` calls
    that `docs/01-architecture.md` and `README.md` show today.
  - Note: 2026-12-03: `json::tests::json_round_trips` checks invariant 2 of
    [`subsystems/codec.md`](subsystems/codec.md) at the tightest `Limits` each generated value
    fits. It also checks that one less on `max_depth`, `max_entries`, `max_string_bytes`, or
    `max_document_bytes` fails with that limit's error. It failed on each of three off-by-one
    bugs planted in the parser's depth, entries, and string checks. With it, 46 unit tests, 4
    integration tests, and 6 doc tests pass, with `SOFTSHELL_SEED` unset and set to 42.
  - Depends: M0.4
  - Do:
    - Port `value`, `json`, `jsonc`, `macros`, `base64`, `test_values`, and
      `tests/downstream.rs` from commit `0460966`, as "The value model" and "JSON and JSONC" in
      [`subsystems/codec.md`](subsystems/codec.md) describe.
    - Add the property test `json_round_trips`.
  - Accept:
    - `Value` has the ten variants of ADR-0013.
    - `value::tests::the_order_is_total` and `json_round_trips` pass.
  - Verify: `cargo test -p softshell-codec --offline --locked` (expect every result `ok`)

- [x] **M0.6 — xtask: guardrail checks and `cargo xtask ci`**
  - Note: 2026-12-03: built and verified on Linux x86_64 with rustc 1.100.1. `cargo xtask ci`
    ran all nine checks in about 10 seconds with a warm build. `xtask` has 73 unit tests and 8
    integration tests. The integration tests, in `xtask/tests/checks.rs`, run the built binary
    against 7 fixture workspaces in `xtask/tests/fixtures/` and check its exact output. Each
    fixture plants a problem beside files that pass; the `ci` fixture breaks all five source
    checks and passes the four cargo checks.
  - Note: 2026-12-03: where the code settled what the spec left open, now described in
    [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md):
    - `deps` reads `Cargo.lock` as written, not `cargo metadata`'s resolve, so it needs neither
      the network nor the registry cache. It also reports a path package outside the members,
      and a `.cargo/config` file, the older name cargo still reads.
    - `layers` also reports a matrix row with no member, and a member in another directory than
      its row names.
    - `unsafe` treats the root of every target but tests, benchmarks, and examples as a crate
      root. It also requires edition 2024, where `#[no_mangle]` and extern blocks need the
      `unsafe` keyword, and scans the Markdown a crate includes as docs with `include_str!`.
    - `features` requires `ticked` on every feature (`[]` for none), and reads only task IDs
      of the form `M<milestone>.<task>`.
    - The source checks skip `tests/fixtures/`, `fuzz/corpus/`, and `xtask/tests/fixtures/`.
  - Note: 2026-12-03: `cargo fmt` has no `--offline` flag, so `xtask` runs every cargo command
    with `CARGO_NET_OFFLINE=true`; invariant 2 of the spec now says so. The root `Cargo.toml`'s
    `[workspace.dependencies]` now holds `softshell-codec` too, for `xtask`.
  - Note: 2026-12-03: the pre-reset `unsafe-audit` allowed `unsafe` in two crates, and three of
    its tests checked those crates' rules (`// SAFETY:` comments, extern blocks, and exported
    macros). ADR-0003 leaves no such crate, so those rules and tests aren't ported, and the
    check's module is `no_unsafe.rs`, since a module named `unsafe_code` names the lint. The
    pre-reset `release-no-dev` command isn't ported either: it isn't one of the nine checks,
    and M8.5 owns that check. Fixed in passing: the ported TOML key scanner reported a string
    that never ends one line late.
  - Depends: M0.5
  - Do:
    - Port `xtask` from commit `0460966` and build the nine checks of "Guardrail checks" in
      [`04-quality.md`](04-quality.md), as [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md)
      describes. Replace the pre-reset `unsafe-audit` with `cargo xtask unsafe` for ADR-0003.
    - `layers` reads the dependency matrix in `01-architecture.md`; `features` reads
      `docs/features.jsonc` with the codec's JSONC parser and the roadmap's ticks.
  - Accept:
    - `cargo xtask ci` runs nine checks and ends with `== ci: all 9 checks passed`.
    - A test for each check shows it fails on a planted violation and names the file: a crate
      root without `#![forbid(unsafe_code)]`, a forbidden matrix edge, a registry dependency, a
      missing header, and a ticked task outside every feature.
  - Verify: `cargo xtask ci` (expect `== ci: all 9 checks passed`);
    `cargo test -p xtask --offline --locked` (expect every result `ok`)

- [x] **M0.7 — fuzz + xtask: the fuzz smoke harness**
  - Note: 2026-12-03: built and verified on Linux x86_64 with rustc 1.100.1. With 60 s each and
    no findings, `cargo xtask fuzz-smoke` ran 1,540,594 inputs through `json` in 71.8 s and 877,995
    through `jsonc` in 63.7 s. Another program kept the disk busy during these runs: two 10 s runs
    of `json` with the same seed ran 202,068 and 87,378 inputs. So treat these counts as low, not as
    the fuzzer's speed. A run's time can pass `--secs` because the deadline is checked between
    inputs, and the printed time includes the cleanup after the last one. `softshell-fuzz` has 43
    unit tests and 5 integration tests, and `xtask` has 75 unit tests and 8 integration tests.
  - Note: 2026-12-03: where the code settled what the spec left open, now described in
    [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md):
    - The `--secs` budget is for mutated inputs and starts after the seeds; `--secs 0` runs the
      seeds alone. Without `--seed`, the seed comes from the clock and is printed.
    - Each input gets 1–16 mutations and is at most 64 KiB. Each target's PCG32 stream is the
      FNV-1a hash of its name, so `--target <t>` replays what `<t>` did in a run of every target.
    - Each target stops at its first finding. A hang ends the whole run, because the worker thread
      still running the input can't be stopped. A target without seeds stops the run with an
      error.
    - `json` and `jsonc` check that each value writes as compact JSON that reads back identical,
      that tight limits only add limit errors, and that JSONC reads a JSON text as JSON does.
    - The fuzzer exits with 0 for no findings, 1 for a finding or a run that couldn't go on, and 2
      for a command line it doesn't understand.
  - Note: 2026-12-03: as the spec requires, the driver rewrites `last-input.bin` before every
    input, which costs three file system calls per input. Under heavy disk writes on ext4, a trace
    showed one `unlink` of that file blocked for 5.8 s. The 2 s hang timer covers only the
    target's own run, so a stalled file call slows a run but isn't reported as a hang. A stall of
    the worker thread itself longer than 2 s, such as a page fault under memory pressure, would
    be.
  - Depends: M0.6
  - Do:
    - Build the fuzz driver and its target table in `softshell-fuzz`, and
      `cargo xtask fuzz-smoke --target <t> --secs <n>`, as "The fuzzer" in
      [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) describes.
    - Add the `json` and `jsonc` targets, with seeds in `fuzz/corpus/json/` and
      `fuzz/corpus/jsonc/`.
  - Accept:
    - A test target that panics on one input has that input found, saved under `fuzz/crashes/`,
      and named in the output.
    - The `json` and `jsonc` targets run 60 seconds each with no finding.
  - Verify: `cargo xtask fuzz-smoke --target json --secs 60` (expect no findings);
    `cargo xtask fuzz-smoke --target jsonc --secs 60` (expect no findings); `cargo xtask ci`
    (expect `== ci: all 9 checks passed`)

- [ ] **M0.8 — ci: the CI workflow on four runners**
  - Note (from M0.9): 2026-12-02: the `gate` job of `.github/workflows/release.yml` runs
    `cargo fmt`, Clippy, and the tests itself, because no CI workflow exists yet. Once `ci.yml`
    does, the gate can check that CI passed on the tagged commit instead (ADR-0021).
  - Note (from M0.4): 2026-12-03: two `core` tests depend on the OS and have run only on Linux.
    `tests/log_file.rs` renames real files in `CARGO_TARGET_TMPDIR`, closing each handle first
    because Windows may refuse to rename an open file, and
    `clock::tests::system_times_convert_and_saturate` skips the times that a platform's
    `SystemTime` can't hold. This task's CI runs them on macOS and Windows for the first time.
  - Note (from M0.6): 2026-12-03: `xtask` and its tests have run only on Linux. Its integration
    tests run Git and nested cargo commands in fixture workspaces, and expect `/` in the paths
    the checks print. A Windows checkout with `core.autocrlf` turns the fixtures' line endings
    into `\r\n`, which the source checks read, but which no run has tested yet.
  - Note (from M0.7): 2026-12-03: `cargo xtask fuzz-smoke` builds `softshell-fuzz` with the
    release profile, a build of its own beside `cargo xtask ci`'s, then runs the targets one after
    another, each for `--secs` after its seeds. So `--secs 30` over `json` and `jsonc` takes a
    little over a minute after the build. On a finding it exits with 1 and leaves the input in
    `fuzz/crashes/<target>/`, which the workflow could upload as an artifact. Its tests have run
    only on Linux; the paths it prints are built with `/` on every OS.
  - Note: 2026-12-04: `.github/workflows/ci.yml` is written, and checked on Linux x86_64 only.
    Its runner labels are `ubuntu-24.04`, `ubuntu-24.04-arm`, `macos-15`, and `windows-2025`,
    each an image version rather than `-latest`. `macos-15` is the oldest Apple Silicon image
    GitHub hosts. The four images ship rustup 1.29.3, which installs the toolchain that
    `rust-toolchain.toml` pins. Both `uses:` lines pin `actions/checkout` v7.0.1, its latest
    release, by full SHA, as `codeql.yml` and `release.yml` do.
  - Note: 2026-12-04: fuzz smoke is a job of its own on `ubuntu-24.04`, so it runs, and reports a
    finding, even when `cargo xtask ci` fails. It uploads no artifact: the log names each target's
    seed, and `--target <t> --seed <s>` replays the run.
  - Note: 2026-12-04: Git on the Windows runner checks files out with `\r\n` line endings
    (`core.autocrlf`). A Linux clone with `core.autocrlf=true` set for every Git command, so the
    fixture repositories of `xtask`'s tests converted too, passed `cargo xtask ci` with all 9
    checks. So line endings alone don't break a check; the Windows job is still the first run on
    Windows itself.
  - Note: 2026-12-04: the first run, 47287401239, came from the push of `4629c49` to `main`, not
    from a pull request. It passed on Linux x86_64 and aarch64 and on macOS aarch64, and the fuzz
    job passed. On Windows, 8 of the 9 checks passed, and `test` failed in
    `clock::tests::system_times_convert_and_saturate`. Windows' `SystemTime` holds only whole
    100 ns intervals: in toolchain 1.100.1, `checked_dur2intervals` in
    `library/std/src/sys/pal/windows/time.rs` (lines 9–15) rounds a `Duration` down, so
    `UNIX_EPOCH` plus 1 ns is `UNIX_EPOCH`. So the test was wrong, not `from_system_time`. With
    the user's agreement, the test now checks each 1 ns case only where the platform holds that
    exact time. It also adds cases at whole 100 ns intervals, which every platform must hold:
    ±100 ns, and each side of both ends of the `Timestamp` range.
  - Note (from M3.8): 2026-12-14: `ci.yml` has a third job, `crash`, which runs
    `cargo xtask crash --minutes 5` on `ubuntu-24.04`, so this task's run must pass it too. And
    `cargo xtask ci` now runs `xtask/tests/crash.rs` and `bench/tests/crash_workload.rs`, which kill
    real `crash-workload` processes over `OsVfs` and verify what each kill left. They have run only
    on Linux, so this task's run is their first on macOS and Windows, where `OsVfs` waits on M1.3
    and M1.4.
  - Note: 2026-12-19: every CI run from 5c8142a (2026-12-15) through 46913ec failed `clippy`,
    `doc`, and `test` on macOS and Windows, because `softshell-bench` imported
    `softshell_platform::os::OsVfs`, which is compiled on Linux only. By the user's choice
    (ADR-0022, Linux gates on `OsVfs` outside `softshell-platform` until M1.3 and M1.4), the two
    `bench` programs refuse to run without `OsVfs`, and the tests that kill `crash-workload` or run
    `cargo xtask crash` are compiled on Linux only. With the import fixed, Clippy's
    `result_large_err` failed on Windows alone, where `StorageError` is larger than on Linux, so
    `bench`'s two error types now box it. Clippy and `cargo doc` pass locally for
    `x86_64-pc-windows-msvc` and `aarch64-apple-darwin`; the tests on those targets wait on this
    task's CI run.
  - Note: 2026-12-19: that run (50588143518) passed on macOS and failed on Windows in
    `budgets_match_overview`, M4.5's test that the benchmark budgets match `docs/00-overview.md`.
    It split the overview on `"\n## Budgets\n"`, which a `\r\n` checkout never holds, so line
    endings can break a check after all. Its parser now reads both. `cargo test` stops at the
    first failing test binary, and this was the second of 45, so the rest had not run on Windows
    since M3.8. A Linux clone with `core.autocrlf=true` passes every test, with and without
    `--features dev`.
  - ⏳ needs a pull request on GitHub: its CI run passes the four `cargo xtask ci` jobs and the
    fuzz job (`gh run list --workflow ci.yml --limit 1`, expect `completed` and `success`)
  - Depends: M0.7
  - Do:
    - Add `.github/workflows/ci.yml` as "CI" in [`04-quality.md`](04-quality.md) and
      [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) describe: `cargo xtask ci` on
      Linux x86_64 and aarch64, macOS aarch64, and Windows x86_64, plus fuzz smoke on Linux
      x86_64.
    - Pin every action by full commit SHA with a version comment, and give the token read-only
      access.
  - Accept:
    - A pull request's CI run passes on all four runners.
    - Every `uses:` line in the workflow names an `actions/` action by a 40-character SHA.
  - Verify: `gh run list --workflow ci.yml --limit 1` (expect `completed` and `success`);
    `grep -n 'uses:' .github/workflows/ci.yml` (expect only `actions/` actions pinned by full
    SHA)

**Exit criteria (M0):** `cargo xtask ci` passes on all four CI runners; `Cargo.lock` lists only
workspace packages; no crate contains `unsafe` code; the ported core and codec tests pass under
their pre-reset names.

---

## M1 — Durable files on three OSes

**Goal:** one file interface, `Vfs`, whose sync, rename, and lock operations mean the same thing
on Linux, macOS, and Windows, built on the standard library alone, plus an in-memory and a
fault-injecting implementation for tests.

**Decisions:** ADR-0003 (no `unsafe` code), ADR-0006 (targets), ADR-0011 (visible only when
durable), and ADR-0018 (our own test tools).

- [x] **M1.1 — platform: the `Vfs` trait, `MemVfs`, and the conformance suite**
  - Note: 2026-12-04: built and verified on Linux x86_64 with rustc 1.100.1, in the modules `vfs`
    (the three traits, `FileLock`, and `OpKind`), `error` (`VfsError` and `VfsErrorKind`), and
    `mem` (`MemVfs`). `VfsError` keeps the OS's `io::Error` as its source, not only its kind, so
    the OS error code reaches the logs. `OpKind`, which M1.5's `FaultVfs::fail_at` takes, names
    each operation of the three traits.
  - Note: 2026-12-04: `lock_exclusive` creates the lock file, empty, if it doesn't exist, because
    a new database has no `LOCK` yet. `WritableFile::len` is the size at open plus that handle's
    appends, and `RandomAccessFile::len` is the size at open, so `OsVfs` can cache both instead of
    asking the OS. Both handle traits gained a provided `is_empty`.
  - Note: 2026-12-04: the suite has 20 cases, each run as its own test by
    `conformance_suite!(module, setup)`, where `setup(case)` returns the `Vfs` and an empty
    directory. The cases check only what Linux, macOS, and Windows do alike; for example, the
    listing case uses no two names that differ only in case, because APFS and NTFS ignore case by
    default. `mem::tests` covers the rest of `MemVfs`, including a model test of 200 random
    sequences of creates, appends, removes, renames, and reads.
  - Note: 2026-12-04: `softshell-platform` has `softshell-core` as a dev-dependency, for
    `testing::check_sized` in the model test. The dependency matrix allows the edge, and M1.2
    makes it a normal dependency for `OsEntropy`.
  - Depends: M0.6
  - Do:
    - Build the `Vfs`, `WritableFile`, and `RandomAccessFile` traits, `VfsError`, `FileLock`, and
      `MemVfs`, as "The `Vfs` trait" and "`MemVfs` and `FaultVfs`" in
      [`subsystems/platform.md`](subsystems/platform.md) describe.
    - Write `crates/platform/tests/conformance.rs` as a suite any `Vfs` can run.
  - Accept:
    - The conformance suite passes over `MemVfs`, including reads from many threads at once and a
      second `lock_exclusive` failing with `Locked`.
  - Verify: `cargo test -p softshell-platform --offline --locked` (expect every result `ok`);
    `cargo xtask ci` (expect `== ci: all 9 checks passed`)

- [x] **M1.2 — platform: `OsVfs` on Linux, and OS-seeded randomness**
  - Note: 2026-12-04: built and verified on Linux x86_64 (ext4) with rustc 1.100.1, in the modules
    `os` (`OsVfs`) and `entropy` (`OsEntropy`). Both are compiled on Linux only, behind
    `#[cfg(target_os = "linux")]`, until M1.3 and M1.4 widen them. `softshell-core` is now a
    normal dependency, for the `Entropy` trait, the edge the matrix allows; `Cargo.lock` didn't
    change.
  - Note: 2026-12-04: `pread(2)` refuses a range that ends past `i64::MAX` with `EINVAL`, which
    the standard library reports as `InvalidInput`; a probe on Linux 7.2 showed it at offsets
    `i64::MAX` and `u64::MAX`. The trait promises `UnexpectedEof` for any read past the end, as
    `MemVfs` gives, so `OsVfs::read_exact_at` checks the range before calling the OS.
    `tests/os_vfs.rs` fails without that check.
  - Note: 2026-12-04: if the rename in `rename_durable` succeeds and the directory sync after it
    fails, the error is the sync's, `OpKind::SyncDir` with the directory, because the file
    already has its new name. The trait docs and the spec say so. `rename_durable` also syncs the
    source's directory when the file moved between directories.
  - Note: 2026-12-04: `File::try_lock` is `flock(2)` here, so a second handle in one process is
    refused too, as the conformance suite expects. `lock_exclusive` creates the lock file without
    truncating it. `OsEntropy` opens `/dev/urandom` on each `fill` and reads exactly the bytes
    asked for, with no buffer, so `03-platforms.md` no longer says it reads 32 bytes per refill.
  - Note: 2026-12-04: `tests/lock_across_processes.rs` runs its own test binary again as the
    child, with only `child_tries_the_lock` selected and an environment variable naming the lock
    file; that test returns at once in a normal run. In `tests/os_vfs.rs`, the failed-sync test
    takes read permission off a directory; a process that ignores permissions, such as root,
    checks that the rename succeeds instead.
  - Note (from M1.1): 2026-12-04: add `conformance_suite!(os_vfs, os_vfs_setup)` to
    `tests/conformance.rs`, with `os_vfs_setup` making a fresh directory for each case under
    `CARGO_TARGET_TMPDIR`, as `crates/core/tests/log_file.rs` does. The suite expects
    `read_exact_at` to fail with `UnexpectedEof` past the end and to succeed on an empty buffer at
    any offset. The standard library's Unix `read_exact_at` does both in 1.100.1
    (`library/std/src/os/unix/fs.rs`, lines 120–134). `VfsError::io` and `VfsError::rename` build
    the errors, and `FileLock::new(path, held)` holds whatever value keeps the lock, such as the
    open `File`.
  - Depends: M1.1
  - Do:
    - Build `OsVfs` for Linux with the standard-library calls in "`OsVfs`: the real filesystem"
      in [`subsystems/platform.md`](subsystems/platform.md), following the Linux contract in
      [`03-platforms.md`](03-platforms.md).
    - Build `OsEntropy` from `/dev/urandom`, as "OS-seeded randomness" describes.
    - Add `crates/platform/tests/lock_across_processes.rs`.
  - Accept:
    - The conformance suite passes over `OsVfs` in a temporary directory.
    - A child process can't lock a `LOCK` file the parent holds.
    - `entropy::tests::two_draws_differ` passes.
  - Verify: `cargo test -p softshell-platform --offline --locked` (expect every result `ok`);
    `cargo xtask ci` (expect `== ci: all 9 checks passed`)

- [ ] **M1.3 — platform: `OsVfs` on macOS, with full-flush syncs verified**
  - ⏳ needs macOS: the conformance suite and `lock_across_processes` on the macOS CI runner
  - Note (from M1.2): 2026-12-04: `OsVfs` and `OsEntropy` are compiled on Linux only. To build
    them on macOS, widen `#[cfg(target_os = "linux")]` on the `os` and `entropy` modules in
    `crates/platform/src/lib.rs`, and on the `OsVfs` parts of `tests/conformance.rs`,
    `tests/os_vfs.rs`, and `tests/lock_across_processes.rs`. The tests assume `try_lock` is
    `flock(2)` and that `pread(2)` refuses a range past `i64::MAX`; check both on macOS.
  - Note (from M1.5): 2026-12-04: two more `cfg` lines name Linux for `OsVfs`'s sake:
    `parent_dir` in `crates/platform/src/vfs.rs`, and the `fault_over_os_vfs` run in
    `tests/conformance.rs`. Widen them with the others.
  - Note (from M3.3): 2026-12-05: the storage engine syncs the WAL through a second handle on
    the segment while appends go on through the first, which the `Vfs` contract allows: a sync
    makes every byte appended to the file durable, through any handle (`WritableFile::sync_data`
    in `crates/platform/src/vfs.rs`). Check that this holds for `F_FULLFSYNC` on macOS.
  - Note (from M0.8): 2026-12-19: ADR-0022 lets `softshell-bench` gate its use of `OsVfs` on
    Linux: `os_vfs` in `bench/src/harness.rs` and in `bench/src/bin/crash-workload/main.rs`, and
    the tests in `bench/tests/crash_workload.rs` and `xtask/tests/crash.rs`. Widen them with the
    others; the tests that check the refusal then run on Windows only.
  - Depends: M1.2, M0.8
  - Decide first: if the pinned standard library doesn't issue `F_FULLFSYNC`, or `sync_all` on a
    directory fails on APFS, how does the engine reach durability on macOS without `unsafe`? Stop
    and ask the user (ADR-0003).
  - Do:
    - Read the pinned toolchain's standard library source and record, in a dated `Note:`, the file
      and lines where `sync_all` and `sync_data` call `F_FULLFSYNC` on Apple targets.
    - Make `OsVfs` and `OsEntropy` build and pass on macOS, following the macOS contract in
      [`03-platforms.md`](03-platforms.md).
  - Accept:
    - The note names the file and lines, for toolchain 1.100.1.
    - The macOS CI job passes the conformance suite and `lock_across_processes`.
  - Verify: `gh api 'repos/rust-lang/rust/contents/library/std/src/sys/fs/unix.rs?ref=1.100.1' --jq .content | base64 -d | grep -n F_FULLFSYNC`
    (expect matches in the Apple branches of the sync functions); `gh run list --workflow ci.yml --limit 1`
    (expect the macOS job `success`)

- [ ] **M1.4 — platform: `OsVfs` on Windows, with directory flushes and renames verified**
  - ⏳ needs Windows: the conformance suite and `lock_across_processes` on the Windows CI runner,
    and a power-cut test in a virtual machine
  - Note (from M1.1): 2026-12-04: the conformance case `remove_keeps_open_readers_working` removes
    a file a reader has open, so it passes on Windows only with read, write, and delete sharing.
  - Note (from M1.2): 2026-12-04: `crates/platform/src/os.rs` uses
    `std::os::unix::fs::FileExt`; the Windows half needs its own `read_exact_at` over `seek_read`
    and its own `sync_dir`. `parent_dir` and the check that refuses reads ending past `i64::MAX`
    don't depend on the OS. Widen the same `cfg` lines that M1.3 widens.
  - Note (from M3.3): 2026-12-05: the storage engine syncs the WAL through a second handle on
    the segment while appends go on through the first, which the `Vfs` contract allows: a sync
    makes every byte appended to the file durable, through any handle (`WritableFile::sync_data`
    in `crates/platform/src/vfs.rs`). Check that this holds for `FlushFileBuffers` on Windows.
  - Note (from M0.8): 2026-12-19: once `OsVfs` is built on every target, remove ADR-0022's Linux
    gates on it (M1.3's note lists them), with the refusal tests and the `NoOsVfs` errors in
    `bench/`, and note on ADR-0022's status line that its exception has ended.
  - Depends: M1.2, M0.8
  - Decide first: if `FlushFileBuffers` on a directory opened with `FILE_FLAG_BACKUP_SEMANTICS`
    fails or doesn't make a rename durable, should `sync_dir` rely on NTFS's journal, or should
    the engine pick the newest valid manifest without a durable rename? Is entropy drawn from
    `RandomState` acceptable for `Id`s and `IDENTITY`? Both are the user's calls.
  - Do:
    - Build the Windows half of `OsVfs` and `OsEntropy`, as "`OsVfs`: the real filesystem" and
      "OS-seeded randomness" in [`subsystems/platform.md`](subsystems/platform.md) describe.
    - Record in dated notes which Windows call `std::fs::rename` makes in toolchain 1.100.1, and
      the result of renaming `CURRENT`, flushing the directory, and cutting the virtual machine's
      power.
  - Accept:
    - The Windows CI job passes the conformance suite and `lock_across_processes`.
    - An SST-like file opened by a reader can be removed, and the reader keeps reading it.
    - The notes record the rename call and the power-cut result.
  - Verify: `gh run list --workflow ci.yml --limit 1` (expect the Windows job `success`); the
    power-cut test: the renamed `CURRENT` names the new manifest after the virtual machine
    restarts

- [x] **M1.5 — platform: `FaultVfs`**
  - Note: 2026-12-04: built and verified on Linux x86_64 with rustc 1.100.1, in the module
    `fault`, compiled under `#[cfg(any(test, feature = "fault-injection"))]`. The feature turns
    on nothing else, and docs.rs builds with it. `parent_dir` moved from `os` to `vfs`, so
    `FaultVfs` names the same directory in a failed rename's sync error as `OsVfs` does.
  - Note: 2026-12-04: the code settles what the spec's sketch left open, and the spec now says
    so. `crash` returns `Result<(), VfsError>`, because it rewrites the wrapped `Vfs`, which can
    fail on a real disk. `fail_at`'s `nth` counts from 1, from the call. A failed operation never
    reaches the wrapped `Vfs`. A crash makes older handles fail with `Other` and releases their
    locks. Directories are durable at once, and files already in the wrapped `Vfs` are durable as
    they are. A torn crash keeps every unsynced write but the last, and cuts the last at the
    largest multiple of `align` not past its end; `Tear::SECTOR` is 512.
  - Note: 2026-12-04: `FaultVfs` doesn't model an OS that discards what a failed sync was
    writing: a retried sync that succeeds makes the bytes durable. ADR-0011 (a failed sync halts
    writes) is what keeps the engine from retrying.
  - Note: 2026-12-04: `cargo xtask ci` builds without features, so it runs `fault::tests` but
    not the conformance suite over `FaultVfs` (`fault_over_mem_vfs`, and `fault_over_os_vfs` on
    Linux). Those need `--features fault-injection` until a crate turns the feature on through a
    dev-dependency, which M3.7 checks. `softshelldb` has no dependencies yet, so the `cargo tree`
    check passes trivially today; `cargo tree -i softshell-platform -e features --features
    fault-injection` printing the feature shows the check would see it.
  - Note: 2026-12-04: 19 tests in `fault::tests` and 40 conformance cases over `FaultVfs` pass.
    The project has no mutation tool, because `cargo mutants` is third party, so 12 small bugs
    were put in by hand, such as tearing at the first unsynced write or keeping handles valid
    after a crash, and each one failed a test.
  - Note (from M1.2): 2026-12-04: when the rename in `rename_durable` succeeds and the directory
    sync fails, the trait docs say the error is `OpKind::SyncDir` with the directory, not
    `RenameDurable`. A `fail_at(OpKind::SyncDir, …)` that fires inside `rename_durable` should
    report it that way.
  - Depends: M1.1
  - Do:
    - Build `FaultVfs`, `DirProfile`, and `Tear` behind the `fault-injection` feature, as
      "`MemVfs` and `FaultVfs`" in [`subsystems/platform.md`](subsystems/platform.md) describes.
    - Run the conformance suite over `FaultVfs` without crashes.
  - Accept:
    - `crash_drops_exactly_the_unsynced_writes`, `crash_keeps_an_aligned_torn_prefix`,
      `directory_operations_follow_the_profile`, and `scheduled_failures_fire_on_the_nth_call`
      pass.
    - A normal build of `softshelldb` doesn't include the `fault-injection` feature.
  - Verify: `cargo test -p softshell-platform --features fault-injection --offline --locked`
    (expect every result `ok`);
    `cargo tree -p softshelldb -e features --offline --locked | grep fault-injection` (expect no
    output)

**Exit criteria (M1):** the conformance suite passes over `MemVfs`, `FaultVfs`, and `OsVfs` on
all four CI runners, and the notes on M1.3 and M1.4 record how each OS's durability was
verified.

---

## M2 — Binary formats

**Goal:** the formats the engine stores, each specified, versioned, round-trip tested, kept as
fixtures, and fuzzed: SDOC documents, keycode keys, SLZ compression, and record framing, plus
conversions between Rust types and `Value`.

**Decisions:** ADR-0013 (the value model and its encodings), ADR-0016 (checksums and versioned
formats), and ADR-0017 (limits on every input).

- [x] **M2.1 — codec: SDOC binary documents**
  - Note: 2026-12-04: built and verified on Linux x86_64 with rustc 1.100.1. `sdoc::field`
    returns a field's value as its tag and payload, so the task added `sdoc::decode_value` to
    decode those bytes. "SDOC" in [`subsystems/codec.md`](subsystems/codec.md) now records
    `decode_value`, what `field` checks, and the exact error and offset of each `SdocErrorKind`. A
    tag of `0x0B` or above is `SdocErrorKind::UnknownTag { tag }`, at the tag's offset.
  - Note: 2026-12-04: a separate encoder in Python, written from the spec alone and not kept in
    the repository, wrote the 13 fixtures in `tests/fixtures/sdoc/v1/`. The Rust encoder writes
    the same bytes for all 13, which `sdoc_writes_version_1_byte_for_byte` checks. The 28 seeds in
    `fuzz/corpus/sdoc/` are those 13, plus 15 that the decoder must reject.
  - Note: 2026-12-04: `cargo xtask fuzz-smoke --target sdoc --secs 60` ran 6,069,073 inputs in
    60.0 s from `--seed 1796415843800243356`, with no findings.
  - Note: 2026-12-04: the project has no mutation tool, because `cargo mutants` is third party,
    so 19 small bugs were put in by hand, such as an off-by-one depth check, accepting any NaN, or
    `field` returning the key instead of the value. Each one failed a test.
  - Note: 2026-12-04: the new `.gitattributes` marks `*.sdoc` as `binary`. Without it, a Windows
    checkout with `core.autocrlf` would turn each `0x0A` byte (the Object tag) into `0x0D 0x0A` in
    any `.sdoc` file that has no NUL byte. Later binary fixtures need a line of their own there.
  - Depends: M0.7
  - Do:
    - Build `sdoc::encode`, `sdoc::decode`, and `sdoc::field`, as "SDOC: binary documents
      (format version 1)" in [`subsystems/codec.md`](subsystems/codec.md) describes.
    - Add fixtures in `tests/fixtures/sdoc/v1/`, and the `sdoc` fuzz target with seeds.
  - Accept:
    - `sdoc_round_trips`, `sdoc_reencodes_identically`, and
      `sdoc::tests::only_the_canonical_nan_decodes` pass.
    - A tag of `0x0B` or above is rejected with the exact error the spec names.
  - Verify: `cargo test -p softshell-codec --offline --locked` (expect every result `ok`);
    `cargo xtask fuzz-smoke --target sdoc --secs 60` (expect no findings)

- [x] **M2.2 — codec: keycode, the order-preserving key encoding**
  - Note: 2026-12-04: built and verified on Linux x86_64 with rustc 1.100.1. The spec left two
    things open, and "Keycode: order-preserving keys" in
    [`subsystems/codec.md`](subsystems/codec.md) now records how the code settles them. Every
    number element is 11 bytes: the correction is the `Int` minus its nearest `f64`, as a signed
    16-bit integer with its sign bit flipped, and it is present, as zero, even when the `f64` is
    exact, because a correction only on some numbers would break the byte order. And
    `keycode::decode` returns each value beside its `Order`, which it tells from the element's
    first byte: the 11 tags and their inverses are 22 different bytes.
  - Note: 2026-12-04: `keycode::encode` checks no limit, as `sdoc::encode` doesn't. `decode`
    rejects a key over `max_key_bytes` with `KeycodeErrorKind::TooLong`, before reading it, and
    nesting past `max_depth` with `TooDeep`.
  - Note: 2026-12-04: a separate encoder in Python, written from the spec's table and not kept
    in the repository, wrote the 13 fixtures in `tests/fixtures/keycode/v1/`. The Rust encoder
    writes the same bytes for all 13, which `keycode_writes_version_1_byte_for_byte` checks. The
    28 seeds in `fuzz/corpus/keycode/` are those 13, plus 15 that the decoder must reject.
    `.gitattributes` marks `*.keycode` as `binary`.
  - Note: 2026-12-04: `cargo xtask fuzz-smoke --target keycode --secs 60` ran 3,812,644 inputs in
    60.0 s from `--seed 1796417266102909749`, with no findings.
  - Note: 2026-12-04: the project has no mutation tool, because `cargo mutants` is third party,
    so 20 small bugs were put in by hand, such as an order key without its sign bit, a depth
    check off by one, or an escaped `0x00` decoded as `0xFF`. 19 failed a test. The 20th dropped
    the decoder's check that a number's correction is the one `encode` writes, which can't change
    the result once its nearest `f64` matches, so the decoder no longer makes that check.
  - Depends: M0.7
  - Do:
    - Build `keycode::encode` and `keycode::decode`, ascending and descending, as "Keycode:
      order-preserving keys" in [`subsystems/codec.md`](subsystems/codec.md) describes.
    - Add fixtures in `tests/fixtures/keycode/v1/`, and the `keycode` fuzz target with seeds.
  - Accept:
    - `keycode_order_matches_value_order` passes, with integers and floats near ±2^53 and ±2^63
      and the canonical NaN.
    - An encoding longer than `max_key_bytes` is an error.
  - Verify: `cargo test -p softshell-codec --offline --locked` (expect every result `ok`);
    `cargo xtask fuzz-smoke --target keycode --secs 60` (expect no findings)

- [x] **M2.3 — codec: SLZ block compression**
  - Note: 2026-12-04: built and verified on Linux x86_64 with rustc 1.100.1. "SLZ: block
    compression" in [`subsystems/codec.md`](subsystems/codec.md) now records how the code settles
    what the spec left open. A literal length of 15 or more puts a varint of the rest right after
    the token, and a match length of 19 or more puts one right after the offset, as LZ4 lays out a
    sequence. The sequence whose literals complete the output is the last: its token's low four
    bits must be zero, so every stream ends with a literals-only sequence, and the empty input is
    `00 00`. It also records the encoder's hash, the size bound of `n + n / 128 + 12` bytes, and
    the exact error and offset of each `SlzErrorKind`.
  - Note: 2026-12-04: a declared length over `max_decompressed_bytes` is
    `SlzErrorKind::TooLarge { max, found }` at offset 0. An offset of 0, or one greater than the
    bytes produced so far, is `SlzErrorKind::OffsetOutOfRange { offset, produced }`, at the
    offset's first byte. `decompress` reserves at most 64 KiB before the stream's bytes produce
    more.
  - Note: 2026-12-04: many streams decompress to the same bytes, so unlike SDOC and keycode, the
    fixtures test the decoder only, and a later encoder may choose other matches within version 1.
    A separate program in Python, written from the spec alone and not kept in the repository,
    built the 9 fixtures in `tests/fixtures/slz/v1/` from explicit lists of sequences, with the
    bytes each decompresses to beside it in a `.raw` file. They include a match at offset 65,535,
    whose `.raw` file is 65,539 bytes. The 20 seeds in `fuzz/corpus/slz/` are those 9 streams,
    plus 11 that the decoder must reject. `.gitattributes` marks `*.slz` and `*.raw` as `binary`.
  - Note: 2026-12-04: `cargo xtask fuzz-smoke --target slz --secs 60` ran 2,372,171 inputs in
    60.0 s from `--seed 1796419243319932021`, with no findings.
  - Note: 2026-12-04: the project has no mutation tool, because `cargo mutants` is third party,
    so 22 small bugs were put in by hand, such as accepting an offset of 0, checking the limit off
    by one, or swapping a token's two fields. Each one failed a test. The two that let a match
    copy from 0 bytes back made a test hang instead of fail, which the run also counts as caught.
  - Depends: M0.7
  - Do:
    - Build `slz::compress` and `slz::decompress`, as "SLZ: block compression (format version
      1)" in [`subsystems/codec.md`](subsystems/codec.md) describes.
    - Add fixtures in `tests/fixtures/slz/v1/`, and the `slz` fuzz target with seeds.
  - Accept:
    - `slz_round_trips` passes over random and highly repetitive inputs.
    - A declared length above `max_decompressed_bytes`, and an offset before the start of the
      output, are each rejected with the exact error the spec names.
  - Verify: `cargo test -p softshell-codec --offline --locked` (expect every result `ok`);
    `cargo xtask fuzz-smoke --target slz --secs 60` (expect no findings)

- [x] **M2.4 — codec: record framing**
  - Note: 2026-12-04: built and verified on Linux x86_64 with rustc 1.100.1. "Record framing
    (format version 1)" in [`subsystems/codec.md`](subsystems/codec.md) now records how the code
    settles what the spec left open. The header is a masked CRC-32C of the type byte and the
    payload, a 16-bit length, and the type, with `FULL` = 1 through `LAST` = 4. The writer makes
    no choices: each fragment takes as much of the record as its block has room for, so each
    sequence of records has one framed form, and the reader accepts only that form. A `FIRST` or
    `MIDDLE` must fill its block and a `LAST` must hold a byte, so with exactly 7 bytes left in a
    block, a record that isn't empty starts with an empty `FIRST`. The writer writes a block's
    1–6 bytes of padding in the same call as the next fragment, so a file that ends inside or right
    after padding was cut.
  - Note: 2026-12-04: the reader stops at the first damage, one of nine `Damage` kinds, and
    `Reader::offset()` is then the end of the last whole record. `CutOff`, `BadChecksum`,
    `PastBlock`, and `NonZeroPadding` are what a cut-short write leaves, so each is a `TornTail`
    in the last block of a `FilePosition::Last` file and `Corruption` anywhere else.
    `UnknownType`, `OutOfOrder`, `ShortFragment`, `EmptyLast`, and `TooLarge` are always
    `Corruption`, because a fragment whose checksum matches was written whole. `MAX_RECORD_BYTES`,
    64 MiB, belongs to the format rather than to `Limits`.
  - Note: 2026-12-04: a separate encoder in Python, written from the spec and not kept in the
    repository, wrote the 11 fixtures in `tests/fixtures/framing/v1/`, each beside a JSON array
    of its records as extended-JSON bytes. The largest, `first-middle-last`, is 70,033 bytes. The
    Rust writer writes the same bytes for all 11, which `framing_writes_version_1_byte_for_byte`
    checks. The 23 seeds in `fuzz/corpus/framing/` are those 11, plus 12 that the reader must
    reject, one for each kind of damage the seed's name gives. `.gitattributes` marks
    `*.framing` as `binary`.
  - Note: 2026-12-04: `cargo xtask fuzz-smoke --target framing --secs 60` ran 965,222 inputs in
    60.0 s from `--seed 1796425464210107484`, with no findings. A second run, after the last
    changes to comments and tests, ran 634,619 inputs in 60.0 s from
    `--seed 1796427735137763218` on a busier machine, also with no findings.
  - Note: 2026-12-04: CRC-32C runs at about 244 MB/s in a test build, so re-reading a whole file
    for every flipped byte or every cut would take minutes. The tests flip every byte of a
    two-block file of 32,909 bytes, and every byte within 16 bytes of a fragment's or a padding's
    edge in three more layouts: three blocks, a block that ends in padding, and an empty
    `FIRST`. They cut each layout at those offsets and at every multiple of 512, the sector size
    of `Tear::SECTOR`. The 19 framing tests take about 9 s of CPU time and 1.3 s of wall time on
    an Intel Core i7-11800H with 16 threads.
  - Note: 2026-12-04: the project has no mutation tool, because `cargo mutants` is third party,
    so 32 small bugs were put in by hand, such as a block end of exactly 7 bytes read as padding,
    a short `FIRST` accepted, a bad checksum that never tears, or the limit checked off by one.
    31 were caught: 28 failed a test, and three made a test hang instead of fail, because the code
    looped without moving forward, which the run also counts as caught. The 32nd stopped the
    reader from marking itself done at a clean end. That can't change what it returns, because a
    reader at the end of its file finds nothing more to read either way.
  - Depends: M0.7
  - Do:
    - Build the framing writer and reader, as "Record framing (format version 1)" in
      [`subsystems/codec.md`](subsystems/codec.md) describes.
    - Add fixtures in `tests/fixtures/framing/v1/`, and the `framing` fuzz target with seeds.
  - Accept:
    - `framing::tests::torn_tail_only_at_the_end_of_the_last_file` passes.
    - Flipping each byte of a framed file in turn yields `Corruption` or `TornTail` with the right
      offset, never a wrong record.
  - Verify: `cargo test -p softshell-codec --offline --locked` (expect every result `ok`);
    `cargo xtask fuzz-smoke --target framing --secs 60` (expect no findings)

- [x] **M2.5 — codec: `ToValue`, `FromValue`, and `record!`**
  - Note: 2026-12-05: built and verified on Linux x86_64 with rustc 1.100.1, in the module
    `convert`. "Typed conversions" in [`subsystems/codec.md`](subsystems/codec.md) now records how
    the code settles what the spec left open. `FromValue` has a provided method, `from_missing`,
    which only `Option<T>` overrides, so a missing `Option` field reads as `None`, as `null` does,
    and `None` writes `null`. Reading is strict: each type reads only the variant it writes,
    except `f64`, which also reads an `Int` it holds exactly. `ConvertErrorKind` has four kinds,
    `MissingField`, `UnknownField { entry }`, `WrongType { expected, found }`, and
    `NotRepresentable { target }`, and the path is a list of `PathSegment`s, each a field or an
    array index.
  - Note: 2026-12-05: a record reports the first problem: a value that isn't an object, then its
    fields in declared order, then the first entry that is no field. `Display` shows the path,
    such as `` `tags.1` ``, but an unknown field by its entry's position, never by its key, which
    came from the value. The conversions cover `bool`, `i8`–`i64`, `u8`–`u32`, `f64`, `String`,
    `Timestamp`, `Id`, `Value`, `Object`, `Vec<T>`, and `Option<T>`. `u64` and `usize` have none,
    because some of their values don't fit an `Int`, and a `Vec<u8>` is an array of integers, so
    a record holds bytes in a `Value` field.
  - Note: 2026-12-05: `convert::tests` has 26 tests, two of them property tests:
    `records_round_trip` and `reading_any_value_explains_itself`, which checks that every error
    names a real problem where its path says, and that it meets every kind of error. Both also
    passed with `SOFTSHELL_SEED` set to 1, 2, 3, 12345, and `0xdeadbeef`. `tests/downstream.rs`
    expands `record!` outside the crate, under Clippy with warnings as errors. There is no fuzz
    target, because the conversions read a `Value` already in memory, not bytes.
  - Note: 2026-12-05: the project has no mutation tool, because `cargo mutants` is third party,
    so 22 small bugs were put in by hand, such as a path segment added at the wrong end, an
    integer cast that truncates, an unknown key shown by `Display`, or `Option` with no value for
    a missing field. Each one failed a test.
  - Depends: M0.6
  - Do:
    - Build `ToValue`, `FromValue`, `ConvertError`, and the `record!` macro, as "Typed
      conversions" in [`subsystems/codec.md`](subsystems/codec.md) describes.
  - Accept:
    - A struct declared with `record!` converts to a `Value` and back unchanged, and a missing or
      mistyped field gives a `ConvertError` naming the field.
  - Verify: `cargo test -p softshell-codec --offline --locked` (expect every result `ok`);
    `cargo xtask ci` (expect `== ci: all 9 checks passed`)

**Exit criteria (M2):** each format has its layout in `codec.md`, version-1 fixtures, a property
test, and a fuzz target that ran 60 seconds with no finding.

---

## M3 — Storage engine I: durable writes and reads

**Goal:** an LSM storage engine that accepts writes, syncs them with group commit, flushes them to
sorted files, recovers after a crash, and serves point reads and range scans at a snapshot, with
crash tests at every sync point.

**Decisions:** ADR-0007 (an LSM tree), ADR-0008 (our own block cache, no `mmap`), ADR-0009 (a
copy-on-write memtable), ADR-0010 (one writer, snapshot readers), ADR-0011 (visible only when
durable), ADR-0016 (checksums and versioned formats), and ADR-0018 (our own test tools).

- [x] **M3.1 — storage: write batches and the WAL**
  - Note (from M2.4): `framing::Reader` takes a whole file's bytes, because `softshell-codec` does
    no I/O, so replay reads each segment into memory first. Read the newest segment with
    `FilePosition::Last` and every older one with `FilePosition::Earlier`. After a `TornTail`,
    `Reader::offset()` is where the valid records end, so the torn tail's size for the `warn` log
    is the file's length minus it. Never append after a torn tail: start a new segment.
  - Note (from M2.4): two risks for the crash tests in M3.7. Damage in the last 32 KiB block of
    the newest segment is a `TornTail` even when whole, synced fragments follow it, so a media
    error there drops synced records with only a warning. And damage that starts before the last
    block is `Corruption`, even when a crash caused it: for example, a filesystem that shows
    zeros for more than a block of lost appended bytes, which `FaultVfs`'s `Tear` never produces.
  - Note: 2026-12-05: built and verified on Linux x86_64 with rustc 1.100.1, in the `key`,
    `error`, `batch`, and `wal` modules. "Internal keys and sequence numbers" and "Write batches
    and the WAL" in [`subsystems/storage-engine.md`](subsystems/storage-engine.md) now record how
    the code settles what the spec left open, with a table of the exact error for each segment
    that doesn't belong. `Sequence::MAX` is 2^56 − 1, and no operation gets `Sequence::ZERO`.
    Internal keys compare by user key and then by trailer, not byte by byte, which would sort `a`
    after `ab`. The reader checks a header's magic, then its version, then its length, so a
    longer header of a later version reports its version. A segment of another version is
    `Corruption` with `UnsupportedVersion`, since `StorageError` has no kind of its own for it.
  - Note: 2026-12-05: both sides refuse an empty batch, a first sequence number of 0, and a last
    one past `Sequence::MAX`. A `WriteBatch` holds its operations encoded, so a decoded batch
    takes as much memory as its record. Replay starts after `after`, and each batch must start
    right after the one before it, across segments too, or replay stops with `SequenceGap`. An
    empty newest segment is a torn tail of 0 bytes, and an empty earlier one is `MissingHeader`.
    A key or value over the replayer's limits is `StorageError::Limit` with the file and offset,
    not corruption. `SegmentWriter::create` syncs the directory, which a `FaultVfs` crash test
    checks: storage's tests reach `FaultVfs` through a dev-dependency on `softshell-platform` with
    the `fault-injection` feature.
  - Note: 2026-12-05: a separate encoder in Python, written from the specs and not kept in the
    repository, wrote the 12 fixtures in `tests/fixtures/wal/v1/`. Beside each `.wal` file, a
    JSON file gives its database, segment number, `after`, and batches. The largest,
    `crosses-a-block`, is 40,131 bytes. `fixtures_v1` reads all 12 as the newest segment and as an
    earlier one, rejects each as another database's, and checks that `SegmentWriter` writes the
    same bytes for all 12. The 26 seeds in `fuzz/corpus/wal_segment/` are the fixtures and 14
    more, and the 18 in `fuzz/corpus/wal_batch/` are 8 valid records and 10 invalid ones.
    `.gitattributes` marks `*.wal` and `*.batch` as `binary`. The fuzzer's usage text now lines
    its descriptions up after the longest target name, `wal_segment`.
  - Note: 2026-12-05: `cargo xtask fuzz-smoke --target wal_segment --secs 60` ran 2,111,558
    inputs in 60.0 s from `--seed 1796498167644666639`, and `--target wal_batch` ran 1,154,047
    in 60.0 s from `--seed 1796498227812023606`, both with no findings. The storage crate has 67
    unit tests, 3 in `fixtures_v1`, and 5 doc tests. By hand, 24 mutations of the checks in
    `batch.rs`, `wal.rs`, and `key.rs` each made a test fail, once
    `a_batch_fits_its_bound_exactly_at_every_varint_width` covered the one the first pass missed:
    `WriteBatch`'s size estimate for a length of exactly 7, 14, or 21 bits.
  - Depends: M1.5, M2.4
  - Do:
    - Build `WriteBatch`, WAL segments, and WAL replay, as "Internal keys and sequence numbers"
      and "Write batches and the WAL" in
      [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describe.
    - Add fixtures in `tests/fixtures/wal/v1/`, and the `wal_segment` and `wal_batch` fuzz
      targets with seeds.
  - Accept:
    - A segment from another database, or with a wrong magic or version, is rejected with the
      exact error the spec names.
    - `fixtures_v1` reads the WAL fixtures.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`);
    `cargo xtask fuzz-smoke --target wal_segment --secs 60` and
    `cargo xtask fuzz-smoke --target wal_batch --secs 60` (expect no findings)

- [x] **M3.2 — storage: the memtable**
  - Note: 2026-12-05: built and verified on Linux x86_64 with rustc 1.100.1, in the `memtable`
    module. "The memtable" in [`subsystems/storage-engine.md`](subsystems/storage-engine.md) now
    records how the code settles what the spec left open. `MemTable` is a B+tree whose nodes hold
    up to 32 entries and split into 16 and 17; a clone is the snapshot. `Arc::make_mut` copies a
    node only while a snapshot shares it, so a later insert of a batch changes in place the nodes
    that an earlier insert of it copied. `apply(first, &batch)` takes batches in sequence-number
    order only, refusing one that doesn't start after the last number held with
    `InvalidInput::SequenceNotAfter`, a new variant; a gap is allowed. `data_bytes` counts each
    version's internal key, trailer included, and a put's value, but not the tree's nodes.
  - Note: 2026-12-05: the storage crate has 24 new unit tests and 2 new doc tests. They check the
    tree's invariants after 20,000 inserts in ascending, descending, and shuffled order (four
    levels), the exact split points (with ascending keys, the root leaf splits on insert 33 and the
    root branch on insert 529), and the exact number of nodes an insert creates, with a snapshot
    held and without. `memtable_model` runs 100 workloads of up to 1,000 batches (about 4,500
    versions), takes snapshots along the way, and checks each one after every later batch: its
    versions in both directions, 200 point reads, and 12 ranges walked from both ends. It takes
    about 8 s in a debug build on an Intel Core i7-11800H. Both passed with `SOFTSHELL_SEED` set to
    1, 2, 3, 12345, and `0xdeadbeef`.
  - Note: 2026-12-05: the project has no mutation tool, so 27 small bugs were put in by hand, such
    as a cursor that skips a child, a split that promotes the wrong separator, a node copied when no
    snapshot shares it, or a read at a sequence number that skips the version written at it. Each
    one failed a test. Four failed only `memtable_model`: one where a range's start falls past the
    end of a leaf, and three in walking backward across leaves.
  - Depends: M0.6
  - Do:
    - Build the persistent copy-on-write B-tree memtable, as "The memtable" in
      [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describes.
  - Accept:
    - `memtable_model` passes: inserts and snapshots match a `BTreeMap` model, and an old
      snapshot never changes.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`)

- [x] **M3.3 — storage: the write path, group commit, and snapshots**
  - Note (from M1.5): 2026-12-04: `visibility_after_sync` needs a `FaultVfs` that holds a sync
    open, and M1.5 built none: it has `crash`, `fail_at`, and `op_count`. `FaultVfs` holds its
    state lock for the whole of every operation but `read_exact_at`. A held sync must release
    that lock while it waits, or every other writer blocks behind it, which M5.3's
    `pipelining_order` can't allow.
  - Note (from M3.1): 2026-12-05: `SegmentWriter` doesn't halt itself after a failed `append` or
    `sync`; the commit path must. When the memtable fills and a new segment starts, sync the old
    segment before `SegmentWriter::create` makes the new one, under every sync policy. Once a
    newer segment exists, replay reads the old one as an earlier segment, where a torn tail is
    `Corruption`, so the database wouldn't open. `WriteBatch::new` clamps its bound to
    `MAX_BATCH_BYTES`, 64 MiB.
  - Note (from M3.2): 2026-12-05: call `MemTable::apply(first, &batch)` after the WAL append, and
    publish the writer view as a clone of the active memtable. The clone makes the next batch's
    first insert copy its path, which is the cost ADR-0009 accepts. After a successful
    `SegmentWriter::append`, `apply` can fail only with `InvalidInput::SequenceNotAfter`, which a
    commit step that numbers each batch after the last one never triggers. Compare
    `MemTable::data_bytes` with `memtable_bytes` to start a new memtable.
  - Note: 2026-12-05: the user decided three questions. `SyncPolicy::Interval` has no default:
    every caller passes its `Duration`, and a zero duration is invalid input. Until M3.5, open
    only creates a database: it makes the directory, gives the database a random ID held in
    memory, and starts WAL segment 1, failing if that segment exists. And switching to a new
    memtable and WAL segment when the memtable fills moves to M3.5, with flushing (the user's
    choice), so M3.3 keeps one memtable and one segment.
  - Note: 2026-12-05: built and verified on Linux x86_64 with rustc 1.100.1.
    `cargo test -p softshell-storage --offline --locked` passed 124 tests and doc tests, 15 of
    them in `tests/write_path.rs`, and `cargo xtask ci` passed all 9 checks. `tests/write_path.rs`
    ran 200 more times, 100 of them pinned to one CPU with `taskset -c 0`, with no failure.
  - Note: 2026-12-05: `FaultVfs::hold_sync(nth)` in `softshell-platform` holds the `nth`
    `sync_data` open with `FaultVfs`'s lock released, as M1.5's note asked. The group-commit leader
    syncs through a second handle on the segment, from `Vfs::open_append`, so appends go on during
    a sync, and the `Vfs` contract now says a sync covers bytes appended through any handle. The
    writer view is a sequence number, not the memtable clone that M3.2's note suggests, because
    nothing reads the memtable through `Storage` until M3.6. The notes under "Sync policies and the
    meaning of durable", "The write path", and "Halting on a failed write or sync" in
    [`subsystems/storage-engine.md`](subsystems/storage-engine.md) record the rest.
  - Depends: M3.1, M3.2
  - Decide first: should `SyncPolicy::Interval` have a default interval, or must every caller
    pass one?
  - Do:
    - Build `Storage::open`, `append`, `write`, `CommitTicket`, `snapshot`, `SyncPolicy`, and
      halting on a failed sync, as "The public interface", "Sync policies and the meaning of
      durable", "The write path", and "Halting on a failed write or sync" in
      [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describe.
  - Accept:
    - `visibility_after_sync`, `group_commit_shares_syncs` (16 commits served by exactly 2
      syncs), and `halt_on_sync_error` pass.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`)

- [x] **M3.4 — storage: SST files and bloom filters**
  - Note (from M0.2): `limits::tests::default_limits_let_a_maximum_document_decompress` in
    `softshell-core` sizes the largest one-entry data block from "SST files" in
    `subsystems/storage-engine.md`: a 4-byte keyspace prefix, an 8-byte internal key trailer,
    three varints of at most 10 bytes, one restart offset and a `u32` restart count, and the
    5-byte block trailer. If the block built here has more framing, or a wider restart count,
    update that test and "Limits" in `subsystems/core.md` in the same change.
  - Note (from M2.3): 2026-12-04: `slz::compress` can't fail and writes at most
    `n + n / 128 + 12` bytes for `n` bytes of input, so it can grow a block a little. Storing a
    block compressed only when SLZ saves at least 12.5% is this task's job: compare the stream's
    length with the block's before choosing compression type 1.
  - Note (from M3.1): 2026-12-05: `InternalKey` has no parser yet. Reading one back from an SST
    block, with checks for its 8-byte trailer and a known kind, is this task's, and so is its
    fuzz coverage through the SST targets.
  - Note: 2026-12-05: built and verified on Linux x86_64 with rustc 1.100.1, in the `sst` and
    `bloom` modules, with `InternalKey::decode`, which reads a key back and checks its 8-byte
    trailer and its kind, as M3.1's note asked. "SST files" in
    [`subsystems/storage-engine.md`](subsystems/storage-engine.md) now records how the code settles
    what the format left open: one encoding for each set of entries, the 12.5% rule on every
    block, the filter's size and bit order, the properties' fields, the layout and the order
    `Table::open` checks it in, and the offset each error names. The data block has exactly the
    framing that M0.2's `default_limits_let_a_maximum_document_decompress` assumes, so neither that
    test nor "Limits" in `subsystems/core.md` changed.
  - Note: 2026-12-05: in `tests/sst.rs`, a `Vfs` that records every read shows that `Table::open`
    rejects a handle outside the file, or over `max_decompressed_bytes`, before reading that block.
    Every one-byte change (XOR with 0x01, 0x80, or 0xFF) and every cut-off copy of a written table
    is `Corruption`, and `sst_model` reads 60 random tables as a `BTreeMap` model does, from both
    ends. A second encoder in Python, written from the specs and not kept in the repository, wrote
    the 12 fixtures in `tests/fixtures/sst/v1/`, each with a JSON file of its options and entries.
    `fixtures_v1` reads all 12 and checks that `TableWriter` writes the same bytes. The largest,
    `mixed-compression`, is 2,706 bytes, and `big-value` holds a 70,000-byte value in 302.
  - Note: 2026-12-05: `cargo xtask fuzz-smoke --target sst_file --secs 60` ran 1,805,042 inputs in
    60.1 s from `--seed 1796529980056990613`, `--target sst_block` ran 1,426,045 in 60.0 s from
    `--seed 1796530040191736427`, and `--target sst_footer` ran 2,048,193 in 60.0 s from
    `--seed 1796530141909093220`, all with no findings. The seeds are 18 files (the 12 fixtures and
    6 invalid ones), 15 blocks (10 valid and 5 invalid), and 19 footers (the fixtures' 12 and 7
    invalid). `.gitattributes` marks `*.sst`, `*.block`, and `*.footer` as `binary`. The storage
    crate's tests and doc tests went from 124 to 200, and all pass.
  - Depends: M1.1, M2.3
  - Do:
    - Build the SST writer and reader, the block format, and the bloom filter, as "SST files" in
      [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describes.
    - Add fixtures in `tests/fixtures/sst/v1/`, and the `sst_block`, `sst_footer`, and `sst_file`
      fuzz targets with seeds.
  - Accept:
    - A block handle outside the file, or larger than `max_decompressed_bytes`, is rejected
      before any read or allocation.
    - `fixtures_v1` reads the SST fixtures.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`);
    `cargo xtask fuzz-smoke --target sst_file --secs 60` (expect no findings)

- [x] **M3.5 — storage: the manifest, flush, and recovery**
  - Note (from M2.4): read the manifest with `framing::FilePosition::Last`, since it is one file.
    Damage that a cut-short write leaves, in its last 32 KiB block, is then a `TornTail`, the torn
    last record that "Recovery" in [`subsystems/storage-engine.md`](subsystems/storage-engine.md)
    drops, and any other damage is `Corruption`.
  - Note (from M3.1): 2026-12-05: pass the manifest's `last_sequence` to `Replayer::new` as
    `after`. Listing the segments in the directory and parsing their names is this task's:
    `segment_name` writes the number in at least six digits. When replay returns a `TornTail`,
    stop replaying that segment, for example by flushing what it replayed and recording a
    `log_number` past it, before the new segment exists. A newer segment makes it an earlier one,
    and its torn tail `Corruption`.
  - Note (from M3.3): 2026-12-05: the user moved switching to a new memtable and WAL segment, when
    the active memtable's `data_bytes` reaches `memtable_bytes`, here from M3.3, to build and test
    it with flushing (the user's choice). M3.3's `Storage::open` only creates a database, with a
    random ID held in memory and WAL segment 1; this task replaces it with the full open.
  - Note (from M3.3): 2026-12-05: `commit::Shared` holds a second handle on the active segment,
    from `Vfs::open_append`, which the group-commit leader syncs through. A new segment needs a new
    sync handle. A sync covers every commit appended when it started, so the switch waits for a
    sync running on the old handle, syncs the old segment, and only then puts in the new handle.
    The random database ID comes from a `Pcg32` seeded by `RandomState`, because
    `OsEntropy` is built on Linux only; once M1.3 and M1.4 build it on macOS and Windows,
    `IDENTITY`'s ID can come from it. `StorageOptions` has only `limits` so far.
  - Note (from M3.4): 2026-12-05: `TableWriter::create(vfs, dir, number, options, limits)` makes
    `dir/tmp/` and creates `dir/tmp/NNNNNN.sst` there, failing if that file exists, and `finish`
    renames it to `dir/NNNNNN.sst` with `rename_durable` and returns a `TableInfo`. Its
    `TableProperties` hold what a version edit records: the smallest and largest internal keys and
    the sequence range. A writer dropped before `finish`, or one that fails, leaves its file in
    `tmp/`, so open must empty `tmp/` before any writer reuses a number. Open each live table with
    `Table::open(vfs, path, limits)`, with limits at least as large as the writer's.
  - Note: 2026-12-06: built and verified on Linux x86_64 with rustc 1.100.1, in the `manifest` and
    `version` modules, the crate-private `tree` and `recovery` modules, and `Storage::flush`. The
    notes in "The manifest, `CURRENT`, and `IDENTITY`" and "Recovery" in
    [`subsystems/storage-engine.md`](subsystems/storage-engine.md) record how the code settles what
    the design left open: the edit's tags and its one encoding, snapshot edits of at most 1 MiB, a
    129 MiB limit on the manifest read whole, one file-number counter for every file, a new manifest
    on every open, and the order open writes in. One flush thread, `softshell-flush`, does every
    flush, so `flush` returns a failure to one caller and `Halted` to the rest. The switch that the
    user moved here from M3.3 happens at the next `append` once `data_bytes` reaches
    `memtable_bytes`, under the commit queue's lock; `memtable_bytes` of 0 switches before every
    commit. A new database takes file number 1 for its first WAL segment and 2 for its manifest.
  - Note: 2026-12-06: `tests/recovery.rs` (15 tests) reopens after a clean close, and, under both
    `DirProfile`s, after a `FaultVfs` crash; checks that a torn tail is dropped, logged at `warn`,
    and never read again; runs `halt_on_flush_error` with the first and second `SyncData` and the
    first `RenameDurable` failing; and cuts a first open and a reopen short at each kind of write
    it makes. `a_second_open_fails_with_locked` in `tests/write_path.rs` replaces M3.3's
    `open_creates_only_a_new_database`, which tested the create-only open this task replaces. A
    second encoder in Python, written from the module docs and not kept in the repository, wrote
    the fixtures: 8 manifests, 4 `CURRENT` files, and 3 `IDENTITY` files, each with a JSON file.
    `fixtures_v1` reads them, checks every decoded edit, and checks that the encoders,
    `write_current`, and `write_identity` give the same bytes. It frames the JSON file's edits
    rather than calling `ManifestWriter::create`, whose snapshot records this build's formats, so
    it holds after another format's version changes. The largest manifest, `crosses-a-block`, is
    40,218 bytes.
  - Note: 2026-12-06: `cargo xtask fuzz-smoke --target manifest --secs 60` ran 2,415,920 inputs in
    60.0 s from `--seed 1796584526023865660`, `--target current_file` ran 2,626,193 in 60.0 s from
    `--seed 1796584526022743538`, and `--target identity_file` ran 2,620,330 in 60.0 s from
    `--seed 1796584526022843411`, all three at the same time and with no findings. The seeds are 31
    manifests (the 8 fixtures, a torn last edit, one over the tight limits, and 21 invalid), 13
    `CURRENT` files (the 4 fixtures and 9 invalid), and 10 `IDENTITY` files (the 3 fixtures and 7
    invalid). `.gitattributes` marks `*.manifest`, `*.current`, and `*.identity` as `binary`. The
    storage crate's tests and doc tests went from 200 to 289, and all pass.
  - Note: 2026-12-06: left for later: immutable memtables queue without a bound until M4.2, and the
    recovered memtable is flushed as one file whatever `memtable_bytes` is. A WAL segment and the
    manifest are each read whole into memory. With custom limits where a document and its key
    don't fit `max_decompressed_bytes`, a flush fails with `Limit` and halts writes.
  - Depends: M3.3, M3.4
  - Do:
    - Build the manifest, `CURRENT`, `IDENTITY`, `LOCK`, flushing, and recovery on open, as
      "The manifest, `CURRENT`, and `IDENTITY`" and "Recovery" in
      [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describe.
    - Add fixtures in `tests/fixtures/{manifest,current,identity}/v1/`, and the `manifest`,
      `current_file`, and `identity_file` fuzz targets with seeds.
  - Accept:
    - A database reopens with every synced commit, after a clean close and after a simulated
      crash.
    - `halt_on_flush_error` passes, and a second open of the same directory fails with `Locked`.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`);
    `cargo xtask fuzz-smoke --target manifest --secs 60` (expect no findings)

- [x] **M3.6 — storage: iterators and range scans**
  - Note (from M3.2): 2026-12-05: `MemTable::range` takes `RangeBounds<[u8]>` over user keys and
    returns every version in internal-key order, whatever its sequence number, as a double-ended
    `Iter` of `Entry` values that borrow the memtable. So the merging iterator keeps its own clone
    of each memtable, skips versions newer than the snapshot, and calls `.rev()` for a reverse scan.
    `MemTable::get` returns a tombstone as an `Entry`, which ends the search of older sources.
  - Note (from M3.4): 2026-12-05: `Table::range` takes the same `RangeBounds<[u8]>` over user keys
    and returns every version in internal-key order, as a double-ended `TableIter` that holds the
    table through an `Arc`. Its items are `Result<TableEntry, StorageError>`, because a data block
    is read and checked only when the iterator reaches it; after an error it ends. `Table::get`
    returns a tombstone as a `TableEntry`, as `MemTable::get` does.
  - Note (from M3.3): 2026-12-05: `Snapshot` holds only a sequence number: `snapshot` returns the
    visible one, and `writer_view` the last one appended. The active memtable sits in the commit
    queue mutex in `commit::Shared`, so making a snapshot pin the memtables, and publishing a clone
    of the active one after each append as M3.2's note suggests, is this task's.
  - Note (from M3.5): 2026-12-06: the version set and the immutable memtables waiting for the flush
    thread, oldest first, are in the `state` mutex of the crate-private `tree::Tree`, and the
    active memtable is in the commit queue. Take the queue's lock before `state`. A flush installs
    its new version and removes its memtable from the queue under one `state` lock, so a reader that
    takes both under that lock sees every version exactly once. There is no table cache until M4.3:
    open each SST file with `Table::open`.
  - Note: 2026-12-10: built and verified on Linux x86_64 with rustc 1.100.1, in the new `iter`
    module (`KeyRange`, `Direction`, and `StorageIter`) and `Storage::get` and `Storage::iter` in
    `db`. The notes in "Reads and iterators" in
    [`subsystems/storage-engine.md`](subsystems/storage-engine.md) record how the code settles what
    the design left open: what a snapshot pins, how a prefix becomes a range, how the merge orders
    its sources and breaks ties, and how an error ends an iterator. A `Snapshot` now holds the
    memtables and the `Version` along with its sequence number. `append` publishes a clone of the
    active memtable under the memtable publish lock in `tree::Tree`, taken after `state`, so readers
    never take the commit queue's lock.
  - Note: 2026-12-10: `tests/iter_model.rs` runs 64 seeded workloads of puts, deletes, snapshots,
    and flushes, with `memtable_bytes` from 0 to 64 MiB. At each snapshot it compares 13 ranges
    (every key, plus 12 random ones, each a prefix one time in three) in both directions, and 50
    gets, against a `BTreeMap` model. It runs in about 8 s in a debug build. `tests/reads.rs` (10
    tests) covers reads across a flush, the writer view, a memtable waiting for its flush, reads
    after writes halt, a damaged SST file reported as `Corruption`, and a read error that ends an
    iterator. The 10 unit tests in `src/iter/tests.rs` build levels 1–6 by hand, because only
    compaction fills them. The storage crate's 314 tests and doc tests all pass.
  - Note: 2026-12-10: with no mutation tool (`cargo mutants` is third party), 20 mutations made by
    hand in a scratch copy each ran the unit tests, `reads`, `iter_model`, `write_path`, and
    `recovery`. The tests caught 19. The one they missed breaks a tie between two sources toward
    the older one; it can't change a result, because two versions tie only when they are the same
    write, with the same value.
  - Note: 2026-12-10: left for later: each read opens every SST file it reaches, until M4.3 adds the
    table cache. Each step of the merge scans every source, so its cost grows with level 0 until
    M4.1 and M4.2 bound it. A `Snapshot` kept alive keeps its memtables in memory after they are
    flushed, and nothing bounds that. A `Snapshot` read through a `Storage` other than the one that
    made it reads the wrong files; the docs of `get` and `iter` state the rule, and no check
    enforces it.
  - Depends: M3.5
  - Do:
    - Build `Storage::get` and `Storage::iter` over a merging iterator, forward and reverse, as
      "Reads and iterators" in [`subsystems/storage-engine.md`](subsystems/storage-engine.md)
      describes.
  - Accept:
    - `iter_model` passes: ranges and prefixes at random snapshots match the model, in both
      directions.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`)

- [x] **M3.7 — storage: crash-point, model, and corruption tests**
  - Note (from M1.5): 2026-12-04: to crash at a sync point, schedule
    `fail_at(OpKind::SyncData, n, …)` or `fail_at(OpKind::SyncDir, n, …)`, run the workload until
    the engine halts, then `crash`: the `n`th sync then made nothing durable. A first run's
    `op_count` gives how many operations a workload makes. Turn the `fault-injection` feature on
    in `softshell-storage`'s `[dev-dependencies]`, then check that `cargo xtask ci` runs the
    `fault_over_mem_vfs` conformance cases, which it doesn't while no crate turns the feature on.
  - Note (from M3.5): 2026-12-06: a `Storage` whose `FaultVfs` crashed keeps its flush thread
    until it is dropped, and that thread can create files after the simulated crash, because new
    handles work. `tests/recovery.rs` crashes only while no flush is queued. `crash_points` must do
    the same, or drop the `Storage` before it reads the directory again.
  - Note (from M3.6): 2026-12-10: `Storage::get(key, &snapshot)` and
    `Storage::iter(range, &snapshot, direction)` read through `Storage`, so `model_random_ops` and
    `corruption` can check what a database serves. A `Snapshot` pins the memtables and the
    `Version` when it is taken, and holds no lock. It must be read through the `Storage` that made
    it: one from before a reopen or from another directory reads the wrong files. A read error ends
    a `StorageIter`: its next item is the error, and then it returns `None`.
  - Note: 2026-12-14: built and verified on Linux x86_64 with rustc 1.100.1, as three test files
    in `crates/storage/tests/`: `crash_points.rs`, `corruption.rs`, and `model_random_ops.rs`. The
    model that `iter_model` compares against moved to `tests/model/mod.rs`, which both model tests
    now share. The notes under "Tests" in
    [`subsystems/storage-engine.md`](subsystems/storage-engine.md) record what the code settles.
    The tests needed no engine change, but found a bug that the last note describes. The storage
    crate's 324 tests and doc tests all pass, and `cargo xtask ci` runs the 20 `fault_over_mem_vfs`
    conformance cases, as M1.5's note asked.
  - Note: 2026-12-14: `crash_points` finds the sync points by running each workload once over a
    `Vfs` that records every `SyncData`, `SyncDir`, and `RenameDurable` in order. It then reruns the
    workload with `FaultVfs::fail_at` on each chosen point, crashes with each tear, reopens, and
    checks the commits it finds. With the default seed, its four workloads (all `Always`, all
    `Interval`, all `Never`, and a mix of the three) make 49, 33, 32, and 37 sync points. With one
    more point after `close`, both directory profiles, and both tears, that is 620 crash points:
    all of them run in about 2 s, and the default sample of 64 in about 0.2 s.
  - Note: 2026-12-14: `corruption` builds three databases: one closed cleanly, one whose second
    flush failed after creating its new WAL segment, and one closed right after a flush. It changes
    each byte of every file with three masks: 6,090 opens, in about 1 s. A changed byte of
    `CURRENT`, `IDENTITY`, the manifest, or an older WAL segment fails the open with `Corruption`.
    One in an SST file makes the read that reaches it return `Corruption`. One in the newest WAL
    segment is read as a torn tail, and the open keeps every commit before that segment.
    `model_random_ops` runs 48 seeded workloads of writes under each sync policy, snapshots, reads,
    flushes, and reopens after a close or a drop, against the model, in about 8 s.
  - Note: 2026-12-14: with no mutation tool (`cargo mutants` is third party), 13 mutations made by
    hand in a scratch copy each ran the three new tests, the unit tests, `recovery`, `write_path`,
    `reads`, and `iter_model`. Every mutation was caught, and the new tests caught 11: each sync
    skipped (an `Always` commit, a new segment's directory, an SST file, a manifest edit, a
    durable write, and the old segment at a switch), every WAL segment read as the last, a flush
    deleting one segment too many, `CURRENT` written after the new segment, the SST block checksum
    check turned off, and recovery not flushing what it replayed. The two they missed don't change
    what a database serves: recovery leaving replayed segments behind (`recovery` checks the
    directory), and manifest replay reading framing corruption as a torn edit, which in every
    `corruption` database the later checks still refuse at open (the manifest's unit tests catch
    it).
  - Note: 2026-12-14: these tests found that a damaged last manifest edit could lose flushed
    commits, and the user chose to fix it in this session. Replay reads damage in the manifest's
    last block as a torn edit and drops it, which the accept criterion's "torn-tail recovery"
    allows. But when that edit is a flush's, the flush has already removed the WAL segments it made
    obsolete, and open deleted the SST file the edit added, because the manifest no longer listed
    it. So a database that made one `Always` commit, flushed, and closed, then had the last byte of
    `MANIFEST-000002` changed, opened at sequence 0 without the key. The first two `corruption`
    databases missed it, because commits after their last flush made replay fail with
    `SequenceGap`, and the test let a torn manifest edit lose commits. Now recovery fails with
    `MissingFile` when the WAL segment the manifest's `log_number` names is missing and a later
    one exists, as "Recovery" in [`subsystems/storage-engine.md`](subsystems/storage-engine.md)
    explains. `corruption` holds a database closed right after a flush, and requires a torn
    manifest edit to keep every commit. `tests/recovery.rs` checks the failing open and the case
    the rule allows, a segment recovery never created.
  - Depends: M3.6
  - Do:
    - Add `crash_points` (in `crates/storage/tests/crash_points.rs`), `corruption`, and
      `model_random_ops`, as the "Tests" section of
      [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describes. `crash_points`
      crashes a seeded sample of 64 sync points by default, and every one when
      `SOFTSHELL_CRASH_POINTS=all`.
  - Accept:
    - Under each sync policy, no acknowledged commit is lost and recovery restores a prefix of the
      commit order, at every sync point, with both `FaultVfs` directory profiles.
    - Flipping any byte of any file type gives `Corruption` or a torn-tail recovery, never a
      wrong value and never a panic.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`);
    `SOFTSHELL_CRASH_POINTS=all cargo test -p softshell-storage --test crash_points --offline --locked`
    (expect every result `ok`)

- [x] **M3.8 — xtask: process-kill crash runs**
  - Note (from M3.7): 2026-12-14: for `cargo xtask crash --exhaustive`, run
    `SOFTSHELL_CRASH_POINTS=all cargo test -p softshell-storage --test crash_points --offline --locked`,
    which crashes all 620 crash points in about 2 s on Linux x86_64. Any value of
    `SOFTSHELL_CRASH_POINTS` other than `all` fails the test, so a misspelled value can't quietly
    run only the sample. A failure names the `SOFTSHELL_SEED` that reproduces it.
  - Note: 2026-12-14: built and verified on Linux x86_64 with rustc 1.100.1. `crash-workload` is a
    binary of `softshell-bench`, in `bench/src/bin/crash-workload/`, so `bench` now depends on
    `core`, `platform`, and `storage`. `cargo xtask crash` is in `xtask/src/crash.rs`, and it reads
    cargo's target directory from a new `target_dir` field of `xtask`'s `Metadata`. "Crash runs" in
    [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) records what the code settles: 5
    minutes by default, a kill delay of 0–999 ms from each round's seed, each round's seed one more
    than the last, verification of a copy of the directory, and a finding's directory moved, not
    copied, to `crash-findings/<seed>/`. `.github/workflows/ci.yml` gains the `crash` job that
    "CI" in that spec names; it uploads no artifact, because the workflow uses no action but
    `actions/checkout`, and its log names the seed that replays the run.
  - Note: 2026-12-14: the verifier doesn't run the `check` that "Crash runs" asks for, because
    `Storage::check` comes with M4.4, whose note says to add it. Until then it compares a forward
    scan, a reverse scan, and a read of each of the workload's 400 keys with the workload's state,
    and requires one more commit to survive a reopen.
  - Note: 2026-12-15: M4.4 added `Storage::check` to the verifier, which now fails a round when
    the check reports a problem.
  - Note: 2026-12-14: on the development machine's ext4 file system, the workload commits about
    every 7 ms, bound by `fsync`, and a round takes about 1 s with its verification.
    `cargo xtask crash --minutes 5` made 354 kills and found all 24,435 acknowledged commits after
    them, with other builds running on the machine for part of that time, and
    `cargo xtask crash --exhaustive` passed every crash point in 1.70 s. The first round after a
    release build can acknowledge nothing within its delay:
    on ext4, a sync waits for the build's writes to reach the disk first.
  - Note: 2026-12-14: the tests are 22 unit tests beside `crash-workload`, which check each
    verdict of `--verify` on databases built over `MemVfs`; 5 in `bench/tests/crash_workload.rs`,
    which kill the built binary; and in `xtask`, 9 unit tests and 3 in `xtask/tests/crash.rs`,
    which run `cargo xtask crash` on this workspace, `crash_runner_catches_lost_ack` among them. That
    file builds the workload in release mode in a target directory of its own,
    `target/tmp/xtask-crash/`; its first run here took about 8 s, the build included. Of 10
    mutations made by hand in a scratch copy, the tests caught 8. They missed two: dropping the
    check that a forward scan returns keys in order, which only a broken iterator would fail, and
    verifying the original directory instead of the copy, which still reports the finding but
    saves the directory as recovery left it, not as the kill did.
  - Depends: M3.7, M1.2
  - Do:
    - Build the `crash-workload` binary in `bench/` and `cargo xtask crash`, which runs it in
      child processes over `OsVfs`, kills each at a random moment, reopens, and checks the
      history; and `cargo xtask crash --exhaustive`, which runs the crash-point tests at every
      sync point, as "Crash runs" in
      [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) describes.
  - Accept:
    - A run reports how many kills it made and finds every acknowledged commit after each one.
    - `crash-workload --ack-early`, which acknowledges commits before they are synced, makes the
      run fail and saves the directory under `target/crash-findings/`.
  - Verify: `cargo xtask crash --minutes 5` (expect zero lost commits);
    `cargo xtask crash --exhaustive` (expect every crash point to pass); `cargo xtask ci` (expect
    `== ci: all 9 checks passed`)

**Exit criteria (M3):** crash tests at every sync point and five minutes of process kills lose no
acknowledged commit, and every corruption the corruption test plants is reported, not served.

---

## M4 — Storage engine II: compaction, caches, and benchmarks

**Goal:** a storage engine that keeps its files in order in the background, bounds its memory,
slows writers before it falls behind, checks its own files, and meets its budgets on the
reference machine.

**Decisions:** ADR-0003 (no `unsafe` code), ADR-0007 (an LSM tree), ADR-0008 (our own block
cache), and ADR-0016 (checksums and versioned formats).

- [x] **M4.1 — storage: leveled compaction**
  - Note (from M3.6): 2026-12-10: a `Snapshot` holds an `Arc<Version>` for as long as the caller
    keeps it, and reads open the files that version lists with no lock held. So compaction may
    delete an input file only once no live `Version` lists it; nothing tracks that yet, because
    until now only open deletes SST files. The read path over levels 1–6 is built: `get` finds at
    most one file per level by binary search, and `iter` makes each level one source that opens its
    files as the walk reaches them. Only the unit tests in `src/iter/tests.rs`, over levels built by
    hand, exercise it until compaction fills those levels.
  - Note (from M3.7): 2026-12-14: `crash_points` relies on nothing running in the background while
    a workload makes its sync points, so that every run makes them in the same order: only an
    explicit `flush` switches the memtable, the `Interval` workload's syncer waits an hour, and the
    flush thread works only while `flush` waits for it. Keep that with compaction: use
    `BackgroundMode::Inline` there, or compact only while the workload waits. Add compactions to
    `model_random_ops` as a new `Op`; the model it shares with `iter_model` is in
    `tests/model/mod.rs`.
  - Note (from M3.8): 2026-12-14: `crash-workload` (`bench/src/bin/crash-workload/main.rs`) opens
    its database with a 16 KiB memtable, so the flush thread writes a level-0 SST file about every
    30 commits, and nothing compacts them yet. Once compaction runs in the background, open the
    workload's database with `BackgroundMode::Threads`, and with sizes small enough that a round of
    about 1 s compacts, so kills land during compactions too. Then run
    `cargo xtask crash --minutes 5`.
  - Note: 2026-12-14: the user chose the shape of compaction filters: a key prefix and the last
    sequence number of the commit that dropped it, `Storage::add_compaction_filter(prefix,
    dropped_at)`, rather than a callback that decides each version. Filters live in memory only.
    "The public interface" in [`subsystems/storage-engine.md`](subsystems/storage-engine.md) and
    "Compaction filters" in [`subsystems/transactions.md`](subsystems/transactions.md) record it.
  - Note: 2026-12-14: "Compaction" in the storage spec lists what the code settled. A level is due
    once its score reaches 1. `compact_range` also rewrites, one file at a time, the files of the
    deepest level it reaches; without that, a dropped prefix's keys in a deepest-level file beside
    other keys would never go, because no score compacts level 6. Compaction threads wait on
    condition variables, not a job channel, as `docs/01-architecture.md` now says. Any failed
    compaction halts writes.
  - Note: 2026-12-14: `crash_points` opens with `BackgroundMode::Inline`, a level-0 trigger of 2,
    and a 256-byte level 1, so its four workloads crash at 59, 53, 47, and 52 sync points, up from
    49, 33, 32, and 37 without compaction; `SOFTSHELL_CRASH_POINTS=all` took 3.5 s here.
    `crash-workload` opens with `BackgroundMode::Threads`, a level-0 trigger of 2, a 32 KiB level
    1, and 16 KiB output files; a 1 s round made about 1,270 commits and left 4 of the 38 SST
    files it numbered. Two runs of `cargo xtask crash --minutes 5`, the second on the final code,
    made 268 and 284 kills and lost none of 18,242 and 20,333 acknowledged commits.
  - Note: 2026-12-14: fixed along the way: `flush` could return before the flush thread deleted
    the WAL segments the flush made obsolete, which "The public interface" says it waits for;
    `flush_returns_only_after_deleting_the_segments_it_made_obsolete` in `tests/recovery.rs` checks
    it. `full_memtables_switch_and_flush` and `a_switch_before_every_commit_keeps_every_commit`
    read every SST file in the directory, which a background compaction can change at any moment,
    so they now open with compaction held off (`l0_compaction_trigger` of `NonZeroUsize::MAX`), the
    user's choice on 2026-12-14; their assertions are unchanged.
  - Note: 2026-12-14: a snapshot pins the files its version lists, so it never reads a
    compaction's new files, and every later reader is at or past the visible sequence number. So
    keeping the versions only live snapshots see, as the spec's rule does, costs disk space while
    those snapshots live without changing any read. Dropping them would need only the visible
    sequence number; weigh it against M4.5's write-amplification numbers before changing the rule.
  - Depends: M3.7
  - Do:
    - Build leveled compaction and compaction filters, as "Compaction" in
      [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describes, with
      `BackgroundMode::Threads` and `BackgroundMode::Inline`.
    - Extend `model_random_ops` with compactions.
  - Accept:
    - `compaction_invariants` passes: no overlap within levels 1–6, and no file deleted while a
      live version lists it.
    - A snapshot reads the same results before and after a compaction.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`);
    `SOFTSHELL_CRASH_POINTS=all cargo test -p softshell-storage --test crash_points --offline --locked`
    (expect every result `ok`)

- [x] **M4.2 — storage: write backpressure**
  - Note: 2026-12-14: built in the crate-private `backpressure` module, `commit`, and the tree, as
    "Backpressure" in [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describes,
    with what the code settled listed there. `append` applies the rules under the commit queue's
    lock, before it writes anything, so one stalled commit holds back the commits behind it, and
    slowed commits run at most about 1,000 a second, from every writer together. Only a commit
    that must switch memtables waits for a flush. `l0_slowdown` and `l0_stop` below
    `l0_compaction_trigger` act as the trigger, since no compaction runs below it to end a stop;
    so the tests that hold compaction off with a trigger of `NonZeroUsize::MAX` are never held
    back. Under `BackgroundMode::Inline` no rule applies. A halt now also wakes the `flushed`
    `Condvar`, for commits waiting on it.
  - Note: 2026-12-14: the stats counter is `Storage::stats`, built early with only the
    backpressure counters of `StorageStats`: `slowed_commits`, `compaction_stalls`,
    `flush_stalls`, and `stall_time`. `StorageOptions` gains `max_immutable_memtables`,
    `l0_slowdown`, `l0_stop`, and `stall_timeout`, and `StorageError` gains `Stalled`.
  - Note: 2026-12-14: `tests/backpressure.rs` commits under `SyncPolicy::Never`, so the only syncs
    are switches', flushes', and compactions'. The flush that makes a compaction due syncs the WAL
    segment it leaves, its SST file, and the manifest, so `FaultVfs::hold_sync(4)` holds the
    compaction's first sync, its new SST file's, with its level-0 files busy. Each test joins
    other threads within 10 s, so a hold on the wrong sync fails the test instead of hanging it.
    Thirty runs in a row passed; with backpressure turned off, four of the six tests fail.
  - Note: 2026-12-14: `cargo xtask crash --exhaustive` passed every crash point, and
    `cargo xtask crash --minutes 5` (seed 1797315937023665392) made 352 kills and lost none of
    23,590 acknowledged commits. `crash-workload` keeps the default thresholds, so the run shows
    that the checks every commit now makes lose nothing; it doesn't show that a kill landed during
    a stall.
  - Note (from M3.5): 2026-12-06: immutable memtables queue for the flush thread in the
    crate-private `tree::Tree` with no bound, and `Tree::wait_flushed` waits on the `flushed`
    `Condvar`. A switch holds the commit queue's lock while it syncs the old WAL segment, so
    commits already wait through every switch.
  - Note (from M4.1): 2026-12-14: the level-0 file count is in `Tree`'s version set, and the tree
    signals its `compacted` `Condvar` after each compaction installs or releases its files, so a
    stalled writer can wait on it. Under `BackgroundMode::Inline` a commit compacts before it
    returns, so level 0 never stays over the trigger; the stall test needs
    `BackgroundMode::Threads` with compactions held back, for example by `FaultVfs::hold_sync` on
    a compaction's SST sync.
  - Depends: M4.1
  - Do:
    - Build the slowdown and stall rules, as "Backpressure" in
      [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describes, with a log line
      and a stats counter for each stall.
  - Accept:
    - A test that holds compaction back sees writers slow down at the first level-0 threshold and
      stop at the last, then resume once compaction catches up.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`)

- [x] **M4.3 — storage: the block cache and table cache**
  - Note (from M3.2): 2026-12-05: `memtable_insert_allocations` in "Tests" in
    [`subsystems/storage-engine.md`](subsystems/storage-engine.md) now allows one node per tree
    level plus one for each node an insert adds by splitting. Its old bound, one node per level
    plus one, fails when splits cascade: a leaf and its full parent both split, for example. M3.2's
    unit tests count the nodes an insert creates by comparing node addresses before and after, so
    the exact count to expect is there.
  - Note (from M3.6): 2026-12-10: every read opens each SST file it reaches with `Table::open`,
    which reads the file's footer, index, filter, and properties blocks. Put the table cache behind
    the crate-private `iter::Tables::open`, which every read calls. `tests/iter_model.rs` keeps its
    workloads small because each of its reads opens every file that overlaps it; once the cache
    lands, its workload can grow.
  - Note (from M4.1): 2026-12-14: `compaction::merge` opens its inputs through `Tables::open` too,
    so the table cache serves compactions as well as reads. `Tree::sweep` deletes the files
    compactions replaced once no version lists them; the cache must drop a deleted file's reader
    then, or it holds the file open. `compact_range` leaves a range's keys in one level, as
    `op_counts::point_lookup_present` expects.
  - Note: 2026-12-15: built and verified on Linux x86_64 with rustc 1.100.1, in the new
    crate-private `cache` module: `BlockCache`, 16 least-recently-used (LRU) shards of decompressed
    data blocks, and `Caches`, which adds the table cache of open `Table` readers.
    `StorageOptions` gains `block_cache_bytes` (64 MiB by default) and `max_open_files` (1,000 by
    default), and 0 turns either cache off. `iter::Tables::open` takes each file from the table
    cache, so reads and compactions share both caches, and `Tree::sweep` drops a file's reader
    before it deletes the file. The notes in "Caches" in
    [`subsystems/storage-engine.md`](subsystems/storage-engine.md) record how the code settles what
    the design left open. One of them changes invariant 10: a block larger than its shard's
    sixteenth of `block_cache_bytes` isn't kept, so the cache never holds more than
    `block_cache_bytes`.
  - Note: 2026-12-15: `block_cache_bound` and 16 other unit tests are in `src/cache/tests.rs`.
    `block_cache_bound` inserts 2,000 blocks of 100–6,000 bytes into a 64 KiB cache, and checks
    each shard and the total after every insert. `tests/caches.rs` (5 tests) counts a database's
    file opens and reads with the caches on and off, and checks that a file a compaction deletes
    leaves the table cache, even after a snapshot pinned it; both deletion tests fail without
    `forget_table` in `Tree::sweep`. The `op_counts` tests are in `tests/op_counts.rs`, over
    `tests/counting/mod.rs`, a `MemVfs` wrapper that counts the opens, reads, and bytes written of
    SST files. The storage crate's 403 tests, doc tests included, pass, and 406 with
    `--features dev`.
  - Note: 2026-12-15: measured with the block cache off, so every block comes from the `Vfs`. Over
    100,000 keys in one compacted file, a present key reads exactly 1 data block, and 78 of 10,000
    absent keys (0.78%) read one, against the limit of 1.2%. A full scan reads 712 data blocks,
    where its limit allows 905, and scans of 1 to 10,000 keys stay within theirs too.
    `write_amplification` runs the spec's workload at 1/4096 of the default sizes: it wrote
    8,347,401 bytes of SST files for 1,375,000 bytes put (6.07×), against the 15× budget. At 1/1024
    of the default sizes it measured 7.29×. In a debug build the five tests take 6.1 s, 2.0 s,
    3.5 s, 1.3 s, and 0.12 s.
  - Note: 2026-12-15: the new `dev` feature in `crates/storage/Cargo.toml` adds
    `MemTable::node_counts`, which `op_counts::memtable_insert_allocations` and
    `memtable::tests::the_node_counts_match_the_tree` need. So that CI runs them on every runner,
    as the M4 exit criteria ask, the `test` check of `cargo xtask ci` now runs the workspace's
    tests a second time, with `--features dev`, whenever a member declares that feature, as
    storage does. `clippy` and `doc` run a second time with it too, so CI lints and documents the
    code `dev` adds, as docs.rs does. Both were the user's choice.
  - Note: 2026-12-15: left for later: the block cache's hit and miss counters, which M4.4's stats
    will report. `tests/iter_model.rs` keeps the small workloads M3.6 gave it, although the table cache
    would now let them grow.
  - Depends: M3.6
  - Do:
    - Build the sharded block cache and the table cache, as "Caches" in
      [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describes.
    - Add the `op_counts` tests listed in the spec's "Tests" section.
  - Accept:
    - `block_cache_bound` passes.
    - `op_counts::point_lookup_present`, `point_lookup_absent`, `range_scan`,
      `write_amplification`, and `memtable_insert_allocations` pass.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`);
    `cargo test -p softshell-storage --features dev --offline --locked op_counts` (expect every
    result `ok`)

- [x] **M4.4 — storage: checkpoints, integrity checks, and stats**
  - Note (from M3.4): 2026-12-05: `Table::open` checks only what it can without reading every data
    block. So `check()` must read every block of each table and compare it with the properties: the
    entry count, the smallest key, the raw data size, and the sequence range. It must also check
    that the filter holds every user key: a lookup trusts the filter, and nothing else checks that
    it does.
  - Note (from M3.7): 2026-12-14: in `tests/corruption.rs`, `closed`, `failed_flush`, and
    `flushed` build the three databases, and `Image::load` copies one with a byte changed: together
    they plant the corruptions `check` must report. Today a changed byte in an SST file is found only when a read
    reaches it, so `check` is the first thing that would find one in a table nothing reads.
  - Note (from M3.8): 2026-12-14: "Crash runs" in
    [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) has `crash-workload --verify` run
    `check`, which doesn't exist yet. Add `Storage::check` to `verify` in
    `bench/src/bin/crash-workload/main.rs`, after the state comparison, and fail the round when it
    reports a problem.
  - Note (from M4.2): 2026-12-14: `Storage::stats` and `StorageStats` exist, with the
    backpressure counters only; they live in `commit::Shared`'s `stats` mutex, which no other lock
    is taken under. Add the other counters "Checkpoints, checks, and stats" lists to
    `StorageStats`, which is `#[non_exhaustive]`, and keep the four that exist.
  - Note (from M4.1): 2026-12-14: the spec's `check()` after every install under the `dev`
    feature isn't built. Versions are installed in `Tree::flush_front` and `Tree::install`. Until
    then `compaction_invariants`, in `src/compaction/tests.rs`, checks invariants 6, 7, and 9
    through test-only accessors: `Storage::tree`, `Snapshot::version`, and
    `Tree::compaction_state`.
  - Note (from M4.3): 2026-12-15: count the block cache's hits and misses in
    `cache::BlockCache::get`, which every data block lookup of a table opened through the caches
    calls, under the lock of the block's shard. `tree::Tree` holds the `Caches`. A
    `block_cache_bytes` of 0 makes every lookup a miss.
  - Note: 2026-12-15: built `Storage::checkpoint`, `Storage::check`, the new public `check`
    module with `CheckReport`, the crate-private `checkpoint` module, and the rest of
    `StorageStats`, with `LevelStats` and `SYNC_BUCKETS`. "Checkpoints, checks, and stats" in
    [`subsystems/storage-engine.md`](subsystems/storage-engine.md) records what the code settled.
    `checkpoint` returns `Result<(), StorageError>`, as the spec's sketch has it. New error
    variants, each in a `#[non_exhaustive]` enum: `CorruptionDetail::DiffersFromManifest`,
    `InvalidInput::DestinationNotEmpty`, and `SstError::FilterMissesKeys`.
  - Note: 2026-12-15: unlike the design, a checkpoint doesn't flush. A flush writes the commits
    after the visible sequence number too, and the copy must hold exactly the visible ones. It copies the SST files of a snapshot's pinned version and writes the snapshot's
    memtables, cut at its sequence number, to new level-0 files. The copy has no WAL segment.
  - Note: 2026-12-15: the `dev` check after each install checks only the level invariants, 6 and
    7, in memory. Listing the directory, to check invariant 9 as well, added a file system
    operation to every install, which broke the operation counts that `tests/write_path.rs`
    asserts under `--features dev`, as `cargo xtask ci` runs it. `compaction_invariants` still
    checks invariant 9, and `check()` reports a missing SST file.
  - Note: 2026-12-15: how the second `Accept` criterion is met: recovery reads `IDENTITY`,
    `CURRENT`, the manifest, and every WAL segment, so a change to one of them fails the open, or
    is a torn tail the open drops, before a check can run. `tests/corruption.rs` now runs `check`
    after every open that succeeds, and requires each change the open lets through, all of them
    in SST files, to be reported as corruption of that file at or before the changed byte; and a
    database recovered past a torn tail, and each unchanged image, to check sound. With `check`
    made to report nothing, four of the `corruption` tests failed, on 849 to 1,086 changes each.
  - Note: 2026-12-15: `user_bytes` counts each put's key and value and each delete's key, from the
    batch, not the memtable's bytes, which add an 8-byte trailer to each key. The four
    `assert_eq!(storage.stats(), StorageStats::default())` lines in `tests/backpressure.rs` now
    compare the four backpressure counters with 0, because a database that held no commit back
    still counts its flushes and syncs. The user agreed to this test change on 2026-12-15.
  - Note: 2026-12-15: `crash-workload --verify` now fails a round when `Storage::check` reports a
    problem, after the state comparison, as the note from M3.8 asked.
  - Depends: M4.1
  - Do:
    - Build `Storage::checkpoint`, `Storage::check`, `CheckReport`, and `StorageStats`, as
      "Checkpoints, checks, and stats" in
      [`subsystems/storage-engine.md`](subsystems/storage-engine.md) describes.
  - Accept:
    - A checkpoint taken during writes opens as a database holding exactly the commits visible
      when it began.
    - `check` reports every corruption the `corruption` test plants, naming the file and offset.
  - Verify: `cargo test -p softshell-storage --offline --locked` (expect every result `ok`)

- [ ] **M4.5 — bench + xtask: the benchmark harness and storage budgets**
  - Note (from M4.3): 2026-12-15: `op_counts::write_amplification` runs the write-amplification
    workload at 1/4096 of the default sizes and measured 6.07×, and 7.29× at 1/1024. More levels
    hold data at a larger size, so the full-size benchmark may measure more. The point-read budget
    for a key in the block cache needs `StorageOptions::block_cache_bytes` (64 MiB by default) to
    hold the workload's blocks.
  - Note: 2026-12-15: built the harness in `bench/src/` (`harness`, `budgets`, `machine`, `data`,
    and `workloads`), the six M4.5 workloads, the YCSB-style workloads A, B, C, E, and F, and
    `cargo xtask bench [<filter>] [--check]`. "Benchmarks" in
    [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) records what the code settled:
    each workload's sizes; `--bin softshell-bench`, because the package has two binaries;
    `amplification` at the default sizes scaled down 16 times, under `BackgroundMode::Inline`; and
    how `random_write` measures the checksum and memtable shares of CPU time. `softshell-bench`
    now also depends on `softshell-codec`, a workspace crate, for the JSON of its results files.
  - Note: 2026-12-15: the first `cargo xtask bench --check` ran on the reference machine while
    another project's `cargo-mutants` run shared it: load average 7–20, I/O pressure
    (`/proc/pressure/io`, the share of time tasks waited on I/O) 45–85%, and `dd` with
    `conv=fdatasync` wrote 256 MiB at 11.4 MB/s. The governor was `performance`, on AC power with
    turbo on, and the ext4 file system was 98% full (11 GB free). So these timings can't settle
    the budgets. The CPU-bound workloads pass with a wide margin, and the amplification numbers,
    which don't depend on timing, stand. Medians of 10 runs:

    | Workload | Result | Budget |
    | :- | :- | :- |
    | `crc32c` | 2.00 GB/s | pass |
    | `point_read_cached` | p50 1.49 µs, 601,521 reads/s, every block from the cache | pass |
    | `random_write` | 175,866 writes/s, p50 4.72 µs | fail |
    | `bulk_load_sorted` | 8.24 MB/s | fail |
    | `recovery_64mib_wal` | 1.66 s (runs from 1.35 s to 17.3 s) | pass |
    | `amplification` | write 4.26×, space 1.21× (largest sample 1.28×) | pass |
    | `ycsb_a`, `_b`, `_c`, `_e`, `_f` | 296,297, 499,669, 486,957, 91,999, and 137,694 ops/s | none |

  - Note: 2026-12-15: ADR-0009's revisit trigger is reached; the checksum triggers aren't.
    Checksums took 1.2% of the committing thread's time and 1.8% of the process's CPU time in
    `random_write` (ADR-0003 and ADR-0016 are reopened above 10%). Memtable inserts took 69.4% and
    62.2% (ADR-0009, the copy-on-write memtable, is reopened above 30%). The first measurement,
    21.7% and 20.6%, inserted into a memtable that nothing else held, so each insert changed its
    nodes in place; the engine publishes a copy after each commit, so each insert copies its path.
    Write amplification is within its budget (ADR-0007), and point reads meet theirs from the block
    cache (ADR-0008). ADR-0012's key prefix isn't measured: no workload's keys have one yet.
  - Note: 2026-12-15: where the two misses' time went. `random_write` is bound by the committing
    thread, 4.72 µs a commit at the median, which writes the WAL with one write call per commit;
    under this run's I/O pressure the kernel may also have throttled those writes. In
    `bulk_load_sorted` no commit stalled and no compaction ran: the commits took about 1 s, and the
    run waited in the final flush. A second run, at 3.82 MB/s, reported a median of 47.3 s of
    flush time for each run's four memtables. SLZ compresses these blocks at 434 MB/s on this
    machine, so the flush thread was waiting on the disk.
  - Note: 2026-12-15: the second `Accept` criterion holds. A 4 µs busy-wait planted at the start of
    `Storage::get` made `cargo xtask bench point_read_cached --check` fail both limits (p50
    5.97 µs, 158,386 reads/s) and exit with 1; the wait was then removed. A busy-wait keeps the
    run short where a sleep, much longer than 4 µs, would not.
  - Note: 2026-12-15: a second `cargo xtask bench --check` ran on the reference machine from 13:10
    to 13:26 with no other program running, and the same two budgets missed. CPU pressure
    (`/proc/pressure/cpu`) stayed under 1%. The load average (3.4–3.8) and the I/O pressure (up to
    37%) came from the run's own writes, because Linux counts tasks waiting on the disk in the load
    average. The governor was `performance`, on AC power with turbo on, and the file system was
    85% full (68 GB free). The disk is slow even when idle: `dd` with `conv=fdatasync` copied
    256 MiB from a file at 19.9 MB/s. Two settings help explain why. The LUKS volume passes no TRIM
    (discard) commands to the drive (`lsblk` shows a discard granularity of 0B for `cryptdata`),
    so the drive never learns which blocks are free. The kernel caps dirty page cache at 256 MiB
    (`vm.dirty_bytes`) and starts writing it back at 128 MiB. Medians of 10 runs:

    | Workload | Result | Budget |
    | :- | :- | :- |
    | `crc32c` | 2.04 GB/s | pass |
    | `point_read_cached` | p50 1.41 µs, 629,276 reads/s, every block from the cache | pass |
    | `random_write` | 183,951 writes/s, p50 4.44 µs, no stalls | fail |
    | `bulk_load_sorted` | 12 MB/s | fail |
    | `recovery_64mib_wal` | 1.44 s (runs from 1.32 s to 7.22 s) | pass |
    | `amplification` | write 4.26×, space 1.21× (largest sample 1.28×) | pass |
    | `ycsb_a`, `_b`, `_c`, `_e`, `_f` | 294,977, 672,987, 553,763, 75,827, and 247,873 ops/s | none |

  - Note: 2026-12-15: why the two still miss. `bulk_load_sorted` is bound by the disk. Each run
    writes its 232 MB of entries to the WAL and then to compressed tables, and once 128–256 MiB of
    dirty pages build up, writes go at the disk's speed. Its runs took from 2.69 s (86 MB/s, with
    most writes still in the page cache) to 25.5 s, and the median run spent 16 s in its flush.
    `random_write` misses for two reasons, which the next note measures: the memtable's
    copy-on-write inserts, and the WAL sync at each memtable switch. Two of its runs took 10.7 s
    and 11.5 s, against 5.1–6.2 s for the other eight, and even the fastest, at 197,135 writes/s,
    misses. Its timed loop also builds each batch, as a caller would. The choices left are the
    user's: change the two budgets, speed up the write path (which may mean revisiting ADR-0009),
    or let TRIM reach the reference machine's drive. LUKS leaves TRIM off by default because it
    shows anyone who reads the raw disk which blocks are unused.
  - Note: 2026-12-15: where a `random_write` commit's time goes. For one run of 11, timers around
    each stage of `Shared::append` and `CommitTicket::wait` summed each stage's time; they were
    then removed, and each adds about 15 ns. Means over the six timed runs without a long switch,
    of 6.70 µs a commit with the timers:

    | Stage | Time | Share |
    | :- | -: | -: |
    | `MemTable::apply`, which copies each node on the key's path | 3.64 µs | 54% |
    | Publishing the memtable to readers, which frees the previous copy's path | 1.26 µs | 19% |
    | The WAL append: the `write` call 0.66 µs, framing and CRC-32C 0.33 µs | 1.16 µs | 17% |
    | The memtable switch check | 0.24 µs | 4% |
    | Checks, locks, backpressure, registering the commit, and waiting | 0.29 µs | 4% |
    | Not covered by a timer, such as dropping the batch | 0.10 µs | 2% |

    In the other four runs, the switch took 7.4–18.1 s in all, and those runs took 13.2–24.4 s
    instead of 6.2–7.5 s. A switch syncs the old WAL segment, about 64 MiB of commits that were
    never synced, on the committing thread while it holds the commit queue's lock, as "Switching"
    in `commit.rs` describes; on this disk that takes seconds, and `stalled_seconds` doesn't count
    it. Memtable nodes hold up to 32 entries, so the five or so nodes on a path hold up to about 160
    entries, each an `Arc` whose count a copy raises and a free lowers. ADR-0009 expected three or
    four nodes copied per write.
  - Note: 2026-12-15: smaller memtable nodes, measured at the user's request before the decision on
    ADR-0009. `MAX_ENTRIES` in `memtable.rs`, the most entries a node holds, was set to 32 (the
    value the storage-engine spec gives), 16, and 8 in turn, then restored; nothing else changed.
    First, a temporary program on one thread, pinned to one CPU, filled a memtable to 64 MiB
    (541,201 keys and values of `random_write`'s sizes), then looked up 1,000,000 keys it held and
    1,000,000 it didn't. Medians of 15 repetitions, with the three sizes run in rotation:

    | Entries per node | Insert, then publish a copy | Insert, nothing else holding it | Lookup, key held | Lookup, key absent |
    | -: | -: | -: | -: | -: |
    | 32 | 3.76 µs | 1.10 µs | 1.25 µs | 1.28 µs |
    | 16 | 3.23 µs | 1.17 µs | 1.37 µs | 1.38 µs |
    | 8 | 2.94 µs | 1.28 µs | 1.53 µs | 1.59 µs |

    Then `cargo xtask bench random_write` ran in two rotations, 32, 16, 8, 32 and then 16, 8, 32,
    each invocation starting once I/O pressure was below 2%:

    | Entries per node | Writes/s | p50 | Memtable share of CPU |
    | -: | :- | :- | :- |
    | 32 | 154,341, 139,288, and 161,837 | 5.23, 5.72, and 5.05 µs | 0.63, 0.62, and 0.63 |
    | 16 | 185,678 and 190,015 | 4.23 and 4.32 µs | 0.60 and 0.61 |
    | 8 | 199,302 and 200,837 | 4.10 and 4.08 µs | 0.56 and 0.58 |

    In the first rotation, `ycsb_a`, half reads and half updates, ran at 216,423 and 225,949 ops/s
    with 32 entries, 304,362 with 16, and 337,871 with 8. `ycsb_c` only reads, so its memtable
    stays empty, and it ran between 526,106 and 640,171 ops/s, in no order by size. So smaller nodes
    trade memtable lookups for writes: 8 entries make an insert 22% cheaper and a lookup 22–24%
    slower. They don't bring the memtable under ADR-0009's 30% trigger: it still takes 56–58% of CPU
    time with 8 entries, and an insert still costs 2.3 times as much as one into a memtable nothing
    else holds. With 8 entries, `random_write` sits at its 200,000 writes/s limit rather than clear
    of it. Compare the sizes with each other rather than with the quiet-machine run above: 32
    entries ran slower this afternoon (p50 5.05–5.72 µs) than in that run (4.44 µs).
  - Note: 2026-12-15: after the node measurements, the user chose to speed up the switch with
    background syncs, and left the node size at 32. Taking the old segment's sync off the commit
    path altogether would let a power loss leave a torn tail in a segment that isn't the newest,
    which recovery reports as corruption, so it would need a version 2 WAL format; the user chose
    against that. Instead, under `BackgroundMode::Threads`, open now starts the WAL syncer, which
    also syncs whenever 1 MiB of commits is unsynced ("Syncs by bytes" in the
    [storage-engine spec](subsystems/storage-engine.md)). A switch still syncs the old segment on
    the committing thread, but only what was appended since the syncer's last sync.
  - Note: 2026-12-15: `random_write` with those background syncs, once another project's mutation
    run on the reference machine had ended. The first invocation started right after
    `cargo xtask ci`, with a load average of 15.5: 114,627 writes/s, with runs of up to 29.1 s. The
    next two made 175,484 and 161,978 writes/s (p50 4.82 and 4.79 µs), and their slowest timed run
    took 11.2 s, against up to 32.1 s the same afternoon without the change. The third ran with
    temporary timers, since removed. In seven of its 11 runs, the syncer made about 130 syncs,
    1.0–1.7 s of syncing off the commit path, and the switch took 6–27 ms instead of seconds. In the
    other four, its syncs averaged 0.08–0.75 s each; the switch took 1.5–2.9 s in three of them,
    and single WAL `write` calls waited up to 6.0 s, for a reason not found (the encrypted volume
    doesn't require stable pages). So the background syncs shorten the switch and the worst runs,
    but the medians stay where they were: at 175,000 writes/s the WAL alone takes about 20 MB/s,
    as much as this disk syncs.
  - Note: 2026-12-15: the release profile comparison that [`05-release.md`](05-release.md) asks
    for. Two passes compared Cargo's defaults (`CARGO_PROFILE_RELEASE_LTO=false` and
    `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16`) with the configured `lto = "thin"` and
    `codegen-units = 1`. The first pass ran the defaults first, and the second ran them second.
    Each cell gives the first pass, then the second:

    | Measure | Cargo's defaults | Configured |
    | :- | :- | :- |
    | `crc32c` | 1.76 and 1.72 GB/s | 1.84 and 2.02 GB/s |
    | `point_read_cached` | 464,639 and 518,602 reads/s | 703,653 and 556,226 reads/s |
    | `ycsb_c` | 409,962 and 666,730 ops/s | 505,646 and 612,287 ops/s |
    | Size of the `softshell-bench` binary | 1,631,248 bytes | 1,406,248 bytes |
    | Clean build of `softshell-bench` | 4.5 s | 10.7 s |

    The configured settings stay. CRC-32C and cached point reads were faster with them in both
    passes, and the binary is 14% smaller, for a clean build about 2.4 times as long. `ycsb_c` went
    each way. The comparison also showed that one invocation's median can differ from the next by as
    much as 63% (`ycsb_c` under the defaults), much more than the 10 runs within an invocation
    differ, so a gap that small needs several invocations to show.
  - ⏳ needs the user's decision on `random_write` and `bulk_load_sorted`, which miss on the
    reference machine with nothing else running: change their budgets, speed up the write path, or
    restore the drive's write speed. Revisiting ADR-0009, whose trigger M4.5 reached, is part of
    that decision. Then `cargo xtask bench --check` there (expect every budget `pass`).
  - Depends: M4.2, M4.3
  - Do:
    - Build `softshell-bench` and `cargo xtask bench <filter>` with `--check`, as
      [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) describes.
    - Add the storage workloads for every budget in [`00-overview.md`](00-overview.md) marked
      "M4.5", including software CRC-32C, and report the share of write-path CPU time spent on
      checksums and on memtable inserts (the triggers of ADR-0003, ADR-0009, and ADR-0016).
    - Record the reference machine's run settings and the first results in a dated `Note:`.
  - Accept:
    - `cargo xtask bench --check` passes every M4.5 budget on the reference machine, and
      `budgets_match_overview` shows `bench/src/budgets.rs` agreeing with the overview.
    - A planted slowdown, such as a sleep in the read path, makes `--check` fail.
  - Verify: `cargo xtask bench --check` on the reference machine (expect every budget `pass`);
    `cargo xtask ci` (expect `== ci: all 9 checks passed`)

- [ ] **M4.6 — cli: `softshell check`, `dump`, and `stats`**
  - Note (from M4.4): 2026-12-15: `Storage` has no read-only open. Recovery flushes the WAL into
    a level-0 file, writes a new manifest and `CURRENT`, and deletes the old WAL segments and
    manifest, so `softshell check`, which the CLI spec says opens the database read-only, would
    change the files it checks. Damage to `IDENTITY`, `CURRENT`, the manifest, or a WAL segment
    also fails the open with `Corruption` before `Storage::check` can run, so `admin::check_dir`
    must report an open that fails with `Corruption` as a problem too, with its file and offset.
  - Depends: M4.4
  - Do:
    - Build `softshelldb::admin` (`check_dir`, `dump_file`, and `stats_dir`), as "Tools for the
      CLI" in [`subsystems/facade.md`](subsystems/facade.md) describes, because the CLI may not
      depend on `softshell-storage`.
    - Build the `softshell` binary's `check`, `dump`, `stats`, and `help` commands, `--version`,
      and the exit codes, as "The `softshell` command" in
      [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) describes.
    - Add end-to-end tests in `crates/cli/tests/` that run the built binary.
  - Accept:
    - `softshell check` exits 0 on a sound database, and 4 on each corrupted fixture, naming the
      file and offset.
    - `softshell` with an unknown command prints usage and exits 2.
  - Verify: `cargo test -p softshell-cli --offline --locked` (expect every result `ok`)

**Exit criteria (M4):** every M4.5 budget passes on the reference machine, the operation-count
tests pass on every CI runner, and `softshell check` finds every corruption the corruption test
plants.

---

## M5 — Transactions and the key-value API

**Goal:** an application opens a database with `Database::open` and reads and writes named
keyspaces in serializable transactions, and durable commits meet their budget.

**Decisions:** ADR-0010 (one writer, snapshot readers), ADR-0011 (visible only when durable),
ADR-0012 (one ordered key space and the catalog), and ADR-0019 (standard-library threads only).

- [ ] **M5.1 — txn: keyspaces and read transactions**
  - Depends: M3.6
  - Do:
    - Build `TxnDb::open`, `open_in_memory`, `KeyspaceId`, `Keyspace`, `begin_read`, and
      `ReadTxn`, as "Opening", "Keyspaces", and "Read transactions" in
      [`subsystems/transactions.md`](subsystems/transactions.md) describe.
  - Accept:
    - `keyspace_isolation` and `reader_never_takes_writer_lock` pass.
    - Keyspace 1 returns `ReservedKeyspace`.
  - Verify: `cargo test -p softshell-txn --offline --locked` (expect every result `ok`)

- [ ] **M5.2 — txn: write transactions**
  - Note (from M4.1): 2026-12-14: the storage engine's filter is
    `Storage::add_compaction_filter(prefix, dropped_at)`, with `remove_compaction_filter(prefix)`,
    the shape the user chose; "Compaction filters" in
    [`subsystems/transactions.md`](subsystems/transactions.md) now describes `register_filter` with
    it. Filters live in memory only. Once no snapshot predates the drop, `compact_range` over the
    prefix removes its keys at once.
  - Depends: M5.1
  - Do:
    - Build `begin_write`, `try_begin_write`, `begin_write_timeout`, `WriteTxn`, `commit`,
      `commit_with`, and rollback on drop, as "Write transactions", "Committing", and "Isolation
      guarantees" in [`subsystems/transactions.md`](subsystems/transactions.md) describe.
  - Accept:
    - `history`, `read_your_writes_model`, `crash_atomic_across_keyspaces`, `rollback_on_drop`,
      `panic_releases_writer_lock`, `too_large_rolls_back`, and
      `reserved_and_dropped_keyspaces` pass.
  - Verify: `cargo test -p softshell-txn --offline --locked` (expect every result `ok`)

- [ ] **M5.3 — txn + bench: commit pipelining and the durable-commit budget**
  - Note (from M4.5): 2026-12-15: add `durable_commits` as a `Workload` in `bench/src/workloads/`,
    listed in `workloads::all()`, and its budget in `bench/src/budgets.rs` with task `"M5.3"`.
    `budgets_match_overview` then requires the overview's M5.3 row to match it. The harness runs a
    workload's runs on one thread, so the workload starts its 16 committing threads itself, with
    `std::thread::scope`, and returns every commit's latency in one `Run`.
  - Note (from M3.3): 2026-12-05: `FaultVfs::hold_sync(nth)` holds the `nth` `sync_data` open
    until the test releases it, with `FaultVfs`'s lock released so other threads' operations go
    on, for `pipelining_order`. `SyncHold::wait_reached` tells the test when the held sync starts.
  - Depends: M5.2, M4.5
  - Do:
    - Release the writer lock before the sync, as "Commit pipelining and the durable-commit
      budget" in [`subsystems/transactions.md`](subsystems/transactions.md) describes.
    - Add the `durable_commits` workload to `softshell-bench`, reporting writer-lock wait as a
      share of commit latency and commits per sync.
  - Accept:
    - `pipelining_order` passes.
    - The durable-commit budget in [`00-overview.md`](00-overview.md) passes on the reference
      machine, and a dated `Note:` records the writer-lock wait share (ADR-0010's trigger is
      20%).
  - Verify: `cargo test -p softshell-txn --offline --locked` (expect every result `ok`);
    `cargo xtask bench --check durable_commits` on the reference machine (expect `pass`)

- [ ] **M5.4 — softshelldb: `Database`, the catalog, and the key-value API**
  - Note (from M4.2): 2026-12-14: `softshell_storage::error::StorageError::Stalled` is new: a
    commit waited longer than `StorageOptions::stall_timeout` for compaction or a flush, wrote
    nothing, and may be retried. None of the six `ErrorKind`s in "Errors" in
    [`subsystems/facade.md`](subsystems/facade.md) fits it, so its kind and its CLI exit code are
    the user's choice to make here; `Io`, whose caller retries later, is the nearest.
  - Depends: M5.2, M2.2, M2.5
  - Do:
    - Build `Database`, `Options`, `SyncPolicy`, the catalog in keyspace 0, `Error` and
      `ErrorKind`, the prelude, and the key-value API, as "Lifecycle", "Options",
      "Transactions", "Key-value keyspaces", "The catalog", and "Errors" in
      [`subsystems/facade.md`](subsystems/facade.md) describe.
    - Add the `catalog_entry` fuzz target with seeds.
    - Add an example in `crates/softshelldb/examples/` that uses keyspaces.
  - Accept:
    - `catalog_model`, `rolled_back_catalog_change_leaves_no_trace`,
      `panicking_write_closure_rolls_back`, `error_kind_survives_wrapping`,
      `second_open_returns_locked`, and `nested_write_on_same_thread_is_an_error` pass.
    - A dropped keyspace's name can be reused, and its ID never is.
  - Verify: `cargo test -p softshelldb --offline --locked` (expect every result `ok`);
    `cargo run -p softshelldb --example keyspaces --offline --locked` (expect it to exit 0);
    `cargo xtask fuzz-smoke --target catalog_entry --secs 60` (expect no findings)

- [ ] **M5.5 — softshelldb: the maintenance thread, checkpoints, and stats**
  - Note (from M4.4): 2026-12-15: `Storage::checkpoint` copies every SST file through the `Vfs`,
    which has no call for a hard link, and writes the memtables, cut at the snapshot, to new SST
    files instead of copying the WAL. "Checkpoints, checks, and stats" in
    [`subsystems/facade.md`](subsystems/facade.md) plans hard links and a WAL copy; either needs
    the `Vfs` and the storage engine to change first.
  - Depends: M5.4, M4.4
  - Do:
    - Build the maintenance thread with the dropped-keyspace sweep and the stats refresh,
      `Database::checkpoint`, `Database::check`, and `Database::stats`, as "The maintenance
      thread" and "Checkpoints, checks, and stats" in
      [`subsystems/facade.md`](subsystems/facade.md) describe.
    - Add `softshell checkpoint`, as [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md)
      describes.
  - Accept:
    - `dropped_keyspace_is_unreadable_then_swept` and `checkpoint_opens_as_database` pass.
    - `softshell checkpoint` writes a copy that opens and passes `softshell check`.
  - Verify: `cargo test -p softshelldb --offline --locked` (expect every result `ok`);
    `cargo test -p softshell-cli --offline --locked` (expect every result `ok`)

**Exit criteria (M5):** an example application stores and reads keys across a crash and a
reopen, and the durable-commit budget passes on the reference machine.

---

## M6 — Documents

**Goal:** collections of JSON-like documents that an application inserts, finds with query
documents, changes with update operators, and indexes on one or more fields, inside the same
transactions as its keys.

**Decisions:** ADR-0013 (the value model and its encodings), ADR-0014 (queries are documents with
a rule-based planner), and ADR-0017 (limits on every input).

- [ ] **M6.1 — expr: paths, filters, the query-document parser, and the evaluator**
  - Depends: M0.7
  - Do:
    - Build `Path`, `Filter::parse`, `Filter::matches`, `Projection`, and `SortSpec`, as "Paths",
      "Filters", and "Projections and sorts" in
      [`subsystems/expressions.md`](subsystems/expressions.md) describe, with exactly the
      operators of ADR-0014.
    - Add the `query_doc` fuzz target with seeds.
  - Accept:
    - `parse_accepts_every_operator`, `parse_rejects_each_invalid_form`, `evaluate_table`,
      `projection_table`, and `deep_nesting_returns_limit_error` pass.
    - The properties `cmp_never_crosses_type_classes` and `not_is_the_complement` pass.
  - Verify: `cargo test -p softshell-expr --offline --locked` (expect every result `ok`);
    `cargo xtask fuzz-smoke --target query_doc --secs 60` (expect no findings)

- [ ] **M6.2 — documents: collections and point operations**
  - Note (from M2.5): 2026-12-05: a `record!` struct rejects any entry that isn't one of its
    fields, so a record read back from a collection needs an `_id` field, because `insert` adds
    one. Its `to_value` writes `null` for a `None` field, so a record with `_id: Option<Id>` set
    to `None` inserts `"_id": null`, which the `_id` rule in `Accept` rejects. Decide whether
    `insert` treats a null `_id` as missing.
  - Depends: M5.4, M2.1, M2.2
  - Do:
    - Build `Collection` with `insert`, `get`, `replace`, and `delete_by_id`, the `_id` rules, and
      the key layout, as "Collections and IDs", "Key layout", and "Operations" in
      [`subsystems/documents.md`](subsystems/documents.md) describe.
  - Accept:
    - `failed_insert_changes_nothing`, `replace_cannot_change_id`, and
      `get_returns_inserted_document` pass.
    - An `_id` that isn't an integer, string, bytes, or `Id` is rejected with the exact error the
      spec names.
  - Verify: `cargo test -p softshell-documents --offline --locked` (expect every result `ok`)

- [ ] **M6.3 — documents: `find` by scan, with projection, sort, and limit**
  - Depends: M6.1, M6.2
  - Do:
    - Build `find` with `project`, `sort`, `skip`, `limit`, and `collect_values`, plus `count` and
      `delete`, as "Operations" in [`subsystems/documents.md`](subsystems/documents.md)
      describes.
  - Accept:
    - The model test `collection_matches_model` passes, before and after a reopen.
    - `sort_without_index_respects_max_results` passes: a sort with no index and no limit over
      more than `max_results` documents returns the limit error.
  - Verify: `cargo test -p softshell-documents --offline --locked` (expect every result `ok`)

- [ ] **M6.4 — expr + documents: update operators**
  - Depends: M6.3
  - Decide first: should `$push` accept `$each` to append several values? ADR-0014's list
    doesn't include it, and the spec leaves it out.
  - Do:
    - Build `Update::parse`, `Update::apply`, and `Update::paths` with `$set`, `$unset`, `$inc`,
      `$push`, and `$pull`, as "Updates" in
      [`subsystems/expressions.md`](subsystems/expressions.md) describes, and the collection's
      update operations in [`subsystems/documents.md`](subsystems/documents.md).
    - Add the `update_doc` fuzz target with seeds.
  - Accept:
    - `update_table`, `inc_overflow_is_an_error`, and the property
      `failed_update_leaves_document_unchanged` pass.
    - `update_cannot_change_id` and `failed_update_changes_nothing` pass.
  - Verify: `cargo test -p softshell-expr -p softshell-documents --offline --locked` (expect every
    result `ok`); `cargo xtask fuzz-smoke --target update_doc --secs 60` (expect no findings)

- [ ] **M6.5 — expr + documents: secondary indexes and the planner**
  - Note (from M2.2): 2026-12-04: `softshell_codec::keycode::Order`, with the variants `Asc` and
    `Desc`, is the order that `IndexField` and `IndexSpec::field` sketch, so they can use it.
    `keycode::encode` checks no limit, so the check behind `DocError::KeyTooLong` must compare
    the encoded key's length with `Limits::max_key_bytes` before the write.
  - Depends: M6.3, M4.5
  - Do:
    - Build `Filter::index_bounds` in `softshell-expr`, as "Index bounds" in
      [`subsystems/expressions.md`](subsystems/expressions.md) describes.
    - Build `IndexSpec` (compound, unique, sparse, and multikey), index maintenance on every
      write, resumable index builds, `hint`, `explain`, `check_collection`, and the planner, as
      "Indexes" and "The planner" in [`subsystems/documents.md`](subsystems/documents.md)
      describe.
    - Add the `indexed_find_1m` workload to `softshell-bench`.
  - Accept:
    - `planner_picks_expected_index`, `unique_index_rejects_int_and_float_equal`,
      `unique_index_missing_fields_collide_unless_sparse`,
      `multikey_unique_dedups_within_a_document`, `parallel_arrays_rejected`,
      `key_too_long_rejected`, `index_build_resumes_after_crash`, the property
      `index_bounds_are_sound`, and `op_counts::indexed_find_reads_only_matching_entries` pass.
    - The indexed-equality budget in [`00-overview.md`](00-overview.md) passes on the reference
      machine.
  - Verify: `cargo test -p softshell-expr -p softshell-documents --offline --locked` (expect
    every result `ok`); `cargo xtask bench --check indexed_find_1m` on the reference machine
    (expect `pass`)

- [ ] **M6.6 — softshelldb: collections and indexes**
  - Depends: M6.4, M6.5
  - Do:
    - Build `create_collection`, `drop_collection`, `collection`, `create_index`, and
      `drop_index` in the facade, index builds on the maintenance thread, and the collection
      checks in `db.check()` and `softshell check`, as "Collections and indexes", "The
      maintenance thread", and "Checkpoints, checks, and stats" in
      [`subsystems/facade.md`](subsystems/facade.md) describe.
    - Add an example in `crates/softshelldb/examples/` that uses a collection and an index.
  - Accept:
    - `index_build_resumes_after_crash` and `ready_index_matches_full_scan` pass, and
      `catalog_model` covers collections and indexes.
    - The planner never uses an index in the `building` state.
  - Verify: `cargo test -p softshelldb --offline --locked` (expect every result `ok`);
    `cargo run -p softshelldb --example notes --offline --locked` (expect it to exit 0)

- [ ] **M6.7 — cli: the REPL, import, and export**
  - Depends: M6.6, M4.6
  - Do:
    - Build `softshell repl` with the key-value, collection, and index commands, and
      `softshell import` and `softshell export`, as "The REPL" and "Import and export" in
      [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) describe.
    - Add the `repl_line` fuzz target with seeds, and end-to-end tests that run the built binary.
  - Accept:
    - Exporting a collection and importing it into an empty database gives identical documents,
      bytes, timestamps, and IDs included.
    - An import with a bad line stops there, prints `line <n>: <error>`, keeps the batches
      committed before it, and exits with that error's code.
  - Verify: `cargo test -p softshell-cli --offline --locked` (expect every result `ok`);
    `cargo xtask fuzz-smoke --target repl_line --secs 60` (expect no findings)

**Exit criteria (M6):** an example application stores, indexes, finds, and updates documents in
transactions with keys; the indexed-equality budget passes on the reference machine; every new
parser ran 60 seconds of fuzzing with no finding.

---

## M7 — Graph

**Goal:** property graphs with labeled, directed edges, neighbor queries, bounded traversals, and
shortest paths, and one transaction that changes keys, documents, and edges together.

**Decisions:** ADR-0012 (one ordered key space), ADR-0015 (one key per edge direction), and
ADR-0017 (limits on every input).

- [ ] **M7.1 — graph: nodes, edges, and adjacency keys**
  - Depends: M5.4, M2.1, M2.2
  - Do:
    - Build `Graph` with `add_node`, `new_node`, `node`, `update_node`, `remove_node`,
      `add_edge`, `edge`, `update_edge`, and `remove_edge`, the key layout, and `check_graph`, as
      "The model", "Key layout", and "Operations" in [`subsystems/graph.md`](subsystems/graph.md)
      describe.
  - Accept:
    - The model test `graph_matches_model` passes, with `check_graph` after every step.
    - `remove_node_with_10000_edges_leaves_no_keys` and
      `remove_node_over_entry_limit_changes_nothing` pass.
  - Verify: `cargo test -p softshell-graph --offline --locked` (expect every result `ok`)

- [ ] **M7.2 — graph: neighbor queries and bounded traversals**
  - Depends: M7.1, M6.1, M4.5
  - Do:
    - Build `neighbors`, `nodes_with_label`, and `traverse` with the `Traversal` builder, as
      "Traversals" in [`subsystems/graph.md`](subsystems/graph.md) describes.
    - Add the `graph_two_hop` workload to `softshell-bench`.
  - Accept:
    - `traversal_stops_at_max_visited`, the property `bfs_yields_nodes_by_depth`, and
      `op_counts::neighbors_read_only_adjacent_keys` pass, and the model test covers `neighbors`.
    - A traversal asking for more than `Limits::max_traversal_depth` or
      `Limits::max_visited_nodes` returns the limit error before it starts.
    - The graph 2-hop budget in [`00-overview.md`](00-overview.md) passes on the reference
      machine.
  - Verify: `cargo test -p softshell-graph --offline --locked` (expect every result `ok`);
    `cargo xtask bench --check graph_two_hop` on the reference machine (expect `pass`)

- [ ] **M7.3 — graph: shortest paths**
  - Depends: M7.2
  - Do:
    - Build `shortest_path` with `PathSpec`, unweighted and weighted, as "Shortest paths" in
      [`subsystems/graph.md`](subsystems/graph.md) describes.
  - Accept:
    - The properties `shortest_path_matches_brute_force` and `queries_are_deterministic` pass.
    - `invalid_weight_is_an_error` passes for a missing, negative, NaN, and infinite weight.
  - Verify: `cargo test -p softshell-graph --offline --locked` (expect every result `ok`)

- [ ] **M7.4 — softshelldb: graphs, and one transaction across three models**
  - Depends: M7.3, M6.6
  - Do:
    - Build `create_graph`, `drop_graph`, and `graph` in the facade, and the graph checks in
      `db.check()` and `softshell check`, as "Graphs, and one transaction across three models"
      in [`subsystems/facade.md`](subsystems/facade.md) describes.
    - Add `crates/softshelldb/tests/crash.rs`, and an example that uses all three models in one
      transaction.
  - Accept:
    - After a crash at any sync point, every transaction that put a key, inserted a document with
      an index entry, and added an edge is either fully present or fully absent.
    - `catalog_model` covers graphs.
  - Verify: `cargo test -p softshelldb --offline --locked` (expect every result `ok`);
    `SOFTSHELL_CRASH_POINTS=all cargo test -p softshelldb --test crash --offline --locked` (expect
    every result `ok`); `cargo run -p softshelldb --example three_models --offline --locked`
    (expect it to exit 0)

- [ ] **M7.5 — cli: graph commands**
  - Depends: M7.4, M6.7
  - Do:
    - Add the graph commands to `softshell repl` and extend the `repl_line` fuzz target, as "The
      REPL" in [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) describes.
  - Accept:
    - An end-to-end test creates a graph, adds nodes and edges, and runs a neighbor query, a
      traversal, and a shortest path through the built binary, checking the exact output.
  - Verify: `cargo test -p softshell-cli --offline --locked` (expect every result `ok`);
    `cargo xtask fuzz-smoke --target repl_line --secs 60` (expect no findings)

**Exit criteria (M7):** an example application changes keys, documents, and edges in one
transaction that survives a crash at every sync point; the graph 2-hop budget passes on the
reference machine.

---

## M8 — Hardening and the first release

**Goal:** an engine that has been fuzzed for hours, soaked under a mixed workload, swept for
security problems, checked on every OS, documented for users, and ready for the maintainer to
release.

**Decisions:** ADR-0016 (checksums and versioned formats), ADR-0017 (limits on every input), and
ADR-0018 (our own test tools).

- [ ] **M8.1 — fuzz: long runs over every decoder**
  - Depends: M7.5
  - Do:
    - Run every target in "The fuzzer" in
      [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) for at least one hour each,
      fix every finding with a regression seed, and record each target's run time and findings in
      a dated `Note:`.
  - Accept:
    - Every target ran an hour with no finding after its last fix.
  - Verify: `cargo xtask fuzz-smoke --secs 3600` (expect no findings)

- [ ] **M8.2 — xtask: the soak test**
  - Depends: M7.4, M3.8
  - Do:
    - Build `cargo xtask soak --minutes <n>` and its workload, as "The soak test" in
      [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) describes.
  - Accept:
    - A 24-hour run on the reference machine shows no memory, open-file, or compaction-debt growth
      by the spec's rule, and a dated `Note:` records its samples.
  - Verify: `cargo xtask soak --minutes 1440` on the reference machine (expect it to pass)

- [ ] **M8.3 — workspace: the security sweep and the per-OS release checklist**
  - ⏳ needs macOS and Windows: the per-OS checklist on each
  - Depends: M8.1, M8.2
  - Do:
    - Run `/security-sweep` over the workspace and fix each finding, or record why it isn't one.
    - Run the per-OS release checklist in [`03-platforms.md`](03-platforms.md) on Linux, macOS,
      and Windows, and script the steps that can run unattended.
  - Accept:
    - The sweep's findings are fixed or answered in a dated `Note:`.
    - The checklist passed on all three OSes for one commit, recorded in a dated `Note:`.
  - Verify: the checklist's commands on each OS (expect every step to pass)

- [ ] **M8.4 — softshelldb + cli: user documentation and examples**
  - Depends: M7.5
  - Do:
    - Write the rustdoc for every public item of `softshelldb`, with examples that run as doc
      tests, and `softshell help` text for every command, as "The prelude, macros, and examples"
      in [`subsystems/facade.md`](subsystems/facade.md) describes.
    - Update the usage section of `README.md` from the API that exists.
  - Accept:
    - `cargo doc` builds with no warnings, and every doc example runs.
  - Verify: `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p softshelldb --offline --locked`
    (expect no warnings); `cargo test --doc -p softshelldb --offline --locked` (expect every
    result `ok`)

- [ ] **M8.5 — ci: the release pipeline**
  - Note (from M0.9): 2026-12-02: the user moved the crates.io publishing, and `make release`,
    to M0.9 (ADR-0021), which reserves every published name. `release.yml` exists from M0.9: this
    task adds `cargo xtask ci`, the binaries, `SHA256SUMS`, `CHANGELOG.md`, and the GitHub release
    to it. Its `crates` job publishes on any tag that names the workspace's version, so the dry
    run below needs a way to run the workflow without that job.
  - Note (from M0.6): 2026-12-03: commit `0460966` has a pre-reset `cargo xtask release-no-dev`
    (`xtask/src/release.rs`), which M0.6 didn't port. It uses `cargo tree` to check that a
    release build of `softshelldb` or `softshell-cli` turns on neither the `dev` nor the
    `fault-injection` feature.
  - Note: 2026-12-06: the user chose to create `CHANGELOG.md` for the 0.2.0 release, the first
    with code, ahead of this task. This task keeps it current instead of creating it.
  - Depends: M8.3, M8.4
  - Do:
    - Add `.github/workflows/release.yml` and `CHANGELOG.md`, as "Release process" in
      [`05-release.md`](05-release.md) and "The release workflow" in
      [`subsystems/cli-and-tools.md`](subsystems/cli-and-tools.md) describe, including the
      binary-size budget and the check that release builds leave out the `dev` and
      `fault-injection` features.
    - Check that every crate name is free on crates.io, and report the result for the maintainer
      to reserve. Publish nothing.
  - Accept:
    - A dry run of the workflow on a test tag builds every target's binary under 10 MB and
      writes `SHA256SUMS`, without publishing.
  - Verify: `gh run list --workflow release.yml --limit 1` (expect the dry run `success`)

**Exit criteria (M8):** the maintainer has reviewed the fuzz, soak, and security results and the
per-OS checklist, and decides whether to tag the first release.

---

## Backlog (each needs a trigger or a decision)

| Item | Trigger / reason |
| :- | :- |
| A network server, wire protocol, and client, with TLS (ADR-0001, ADR-0019) | An issue shows an application that must reach a database from another process or host |
| Time-series data model (ADR-0001) | An issue shows a time-series workload where documents with a timestamp index miss a budget |
| Full-text search (ADR-0001) | An issue asks for text queries that equality, range, and `$prefix` can't answer |
| Vector search (ADR-0001) | An issue asks for nearest-neighbor queries over stored vectors |
| Aggregation pipeline for collections (ADR-0014) | An issue shows grouped counts or sums that application code can't compute within a budget |
| Concurrent writers with optimistic concurrency (ADR-0010) | M5.3 shows writer-lock wait above 20% of commit latency at 16 committing threads |
| Hardware CRC-32C, an `unsafe` exception (ADR-0003, ADR-0016) | M4.5 shows checksums above 10% of write-path CPU time |
| Direct I/O with aligned buffers (ADR-0008) | M4.5 shows double caching keeping a read budget from passing |
| Encryption at rest (ADR-0020) | A user must store data on a disk without OS encryption, or a contract requires it |
| Replication (ADR-0001) | An issue asks for a standby copy that follows a primary |
| Code coverage through rustup's `llvm-tools` component | The user adds `llvm-tools` to the Platform in `.claude/rules/dependencies.md` |
| Mutation testing with a tool of our own | Coverage is measured and an issue shows tests passing a known-wrong change |
| Intel Macs (ADR-0006) | An issue asks for macOS on x86_64 and a CI runner for it exists |
