# Subsystem: the CLI and tools (`softshell-cli`, `xtask`, `softshell-bench`, `softshell-fuzz`)

This spec covers the programs around the engine: the `softshell` command that inspects and
maintains a database, the workspace skeleton, the `xtask` build automation and its guardrail
checks, the fuzzer, the crash runner, the benchmarks, and the CI and release workflows. Together
they will guarantee that every pull request passes the same checks on every supported OS, that no
third-party crate or `unsafe` code enters the workspace, and that every decoder, sync point, and
budget is tested. ADR-0002 (first-party dependencies only), ADR-0003 (no `unsafe` code), ADR-0004
(an Apache-2.0 header on every source file), ADR-0005 (layered crates), ADR-0017 (limits on every
input), and ADR-0018 (our own fault-injecting file system, process kills, and fuzzer) shaped them.
Each section names the roadmap task that builds what it describes.

## Why build the tools here

The usual tools, such as `cargo fuzz`, `criterion`, `cargo deny`, and `clap`, are third-party
crates, which ADR-0002 rules out. Writing the checks in Rust, as a workspace member run with
`cargo xtask`, also means they run the same way on Linux, macOS, and Windows, with no shell
scripts. The cost is code to maintain, and a fuzzer without coverage guidance, which finds deep
bugs more slowly than libFuzzer (ADR-0018 says when to revisit that).

## The workspace skeleton

Built in M0.1, as "Workspace layout" in `docs/01-architecture.md` shows:

- `rust-toolchain.toml` pins 1.100.1 with the `rustfmt` and `clippy` components.
- The root `Cargo.toml` lists every crate of the dependency matrix as a member, sets
  `edition = "2024"`, `rust-version = "1.100.1"`, `license = "Apache-2.0"`, and the version in
  `[workspace.package]`, and holds `[workspace.lints]` with `unsafe_code = "forbid"`.
- `.cargo/config.toml` holds only the `xtask` alias. `clippy.toml` allows `unwrap` and `expect`
  in tests.
- Each crate starts as a stub: a manifest with `[lints] workspace = true`, and a `lib.rs` or
  `main.rs` that begins with the license header, `#![forbid(unsafe_code)]`, and a doc comment
  naming its spec.

## The `softshell` command

`softshell-cli` builds the `softshell` binary. It parses its arguments with
`softshell_core::cli` (M0.4) and reaches the database only through the `softshelldb` facade.
Before the facade's `Database` exists (M5.4), `check`, `dump`, and `stats` call the
`softshelldb::admin` functions that M4.6 adds over the storage engine
(`docs/subsystems/facade.md`).

| Command | What it will do | Task |
| :- | :- | :- |
| `softshell check <dir>` | Open the database read-only, run every integrity check, and print each problem with its file or keyspace | M4.6 |
| `softshell dump <wal\|sst\|manifest> <file>` | Decode one file for debugging; keys print as escaped bytes, and as decoded keycode where they decode | M4.6 |
| `softshell stats <dir> [--json]` | Open the database read-only and print its stats | M4.6 |
| `softshell checkpoint <dir> <dest>` | Write a consistent copy of the database to the empty directory `dest` | M5.5 |
| `softshell repl <dir>` | Read one command per line from standard input and print each result | M6.7 |
| `softshell import <dir> <collection> <file.jsonl> [--batch <n>]` | Insert the documents of a JSON Lines file | M6.7 |
| `softshell export <dir> <collection> [--out <file>]` | Write every document of a collection as JSON Lines | M6.7 |

`softshell help [<command>]` and `softshell --version` work from M4.6. `check` and `stats` open
databases with `Options::read_only(true)`, so they never change a file.

### Exit codes

Each failure maps to an exit code by its `ErrorKind` ("Errors" in `docs/01-architecture.md`), so
a script can react to the kind without parsing messages:

| Code | Meaning |
| :- | :- |
| 0 | Success; for `check`, no problem found |
| 1 | Invalid input: a malformed document, query, file, or name |
| 2 | The command line wasn't understood |
| 3 | A `Limits` value was exceeded |
| 4 | Corruption; for `check`, at least one problem found |
| 5 | An I/O error |
| 6 | Another process has the database open |
| 7 | The database halted after a failed sync (ADR-0011) |
| 101 | A panic, which Rust's runtime reports with this code; it is always a bug |

### The REPL

M6.7 builds the REPL with the key-value, collection, and index commands, and M7.5 adds the graph
commands. It reads lines with `std::io::stdin().lines()`, with no line-editing library, and prints
the prompt only when standard input is a terminal (`std::io::IsTerminal`). Each line is a JSONC
document (JSON with comments and trailing commas) with a `cmd` field, parsed under `Limits`; each
command runs in a transaction of its own. Values use the extended-JSON forms that
`docs/subsystems/codec.md` defines, so bytes, timestamps, and IDs survive the round trip.

```text
softshell> {"cmd": "insert", "collection": "notes", "doc": {"title": "Tide tables", "tags": ["ocean"]}}
{"_id": {"$id": "01JF8Z3K6Q2W5T7V9X1Y3Z5A7B"}}
softshell> {"cmd": "find", "collection": "notes", "filter": {"tags": "ocean"}, "limit": 10}
{"_id": {"$id": "01JF8Z3K6Q2W5T7V9X1Y3Z5A7B"}, "title": "Tide tables", "tags": ["ocean"]}
```

`{"cmd": "help"}` lists every command. A failed command prints `error: <message>` and the REPL
goes on; at the end of input it exits with code 0.

### Import and export

- `import` reads extended-JSON documents, one per line, and inserts them in transactions of 1,000
  documents (`--batch` changes the size). It stops at the first line that fails, prints
  `line <n>: <error>` and how many documents it imported, and exits with that error's code.
  Batches committed before the failing line stay committed.
- `export` reads every document of the collection from one snapshot, in `_id` order. With
  `--out`, it writes `<file>.tmp`, syncs it, and renames it to `<file>`, so a failed export leaves
  no partial file behind.

## `xtask`

`xtask` is the build automation, run as `cargo xtask <command>`. It depends only on
`softshell-core` and `softshell-codec` (ADR-0005), and runs everything else through `cargo`. It
never reaches the network, publishes, or reads a secret: every `cargo` command it runs has
`CARGO_NET_OFFLINE=true` in its environment, and every one but `cargo fmt`, which has no such
flags, also passes `--offline` and `--locked`. It lists files with `git ls-files`, tracked files
and untracked ones that aren't ignored, so it runs in a Git checkout. It reads the members'
manifests with `cargo metadata --no-deps` and the project's own JSON parser, and reads
`Cargo.lock` as written, so no check needs the registry cache.

| Command | Purpose | Task |
| :- | :- | :- |
| `ci` | Run all nine guardrail checks and print a summary | M0.6 |
| `deps`, `layers`, `headers`, `unsafe`, `features` | Run one guardrail check | M0.6 |
| `fuzz-smoke [--target <t>] [--secs <n>] [--seed <s>]` | Run fuzz targets under a time budget | M0.7 |
| `crash [--minutes <n>] [--seed <s>] [--ack-early]` | Run process-kill crash runs | M3.8 |
| `crash --exhaustive [--seed <s>]` | Run the crash-point tests at every sync point | M3.8 |
| `bench [<filter>] [--check]` | Run benchmark workloads, and with `--check` enforce the budgets | M4.5 |
| `soak --minutes <n>` | Run the long mixed workload | M8.2 |
| `help` | List the commands and the exit codes | M0.6 |

Exit codes: 0 when every check passed, 1 when a check found a problem or couldn't run, and 2 for
a command line it doesn't understand. Cargo's own code 101 means `xtask` itself failed to build or
panicked.

M0.6 built `ci`, `help`, and the nine checks as this section and the next describe. The
workspace `xtask` checks is the parent of `CARGO_MANIFEST_DIR`, which `cargo run` sets, so its
tests point the built binary at a fixture workspace by setting that variable.

### `cargo xtask ci`

`ci` runs the nine checks below, the quick ones first, and keeps going after a failure so one run
reports everything. Each check prints a line `== <check>`, then each problem it finds as
`<file>: <message>` or `<file>:<line>: <message>`, then `<n> problem(s)` or `ok`. The cargo checks
show cargo's own output instead of problems. A passing run ends with `== ci: all 9 checks
passed`; a failing one ends with `== ci: <k> of 9 checks failed: <names>`.

| Check | Fails when |
| :- | :- |
| `deps` | `Cargo.lock` holds a package that isn't a member (from a registry, a Git URL, or a path outside the members); a manifest declares a dependency that isn't a path dependency on a member; a `Cargo.toml` or `Cargo.lock` exists outside the root and the members; the root uses `[patch]` or `[replace]`; `.cargo/config.toml` holds anything but the `xtask` alias, or `.cargo/config` exists; or a Git submodule exists. A crate the user approves later goes in `xtask/deps-allowlist.txt` as `<name> <version> ADR-NNNN`, citing an `Accepted` ADR, and manifests must require it at exactly that version (`= x.y.z`); the file starts empty (ADR-0002) |
| `layers` | A crate depends, as a normal, dev, or build dependency on any target, on a workspace crate its row of the dependency matrix doesn't list; a member has no row, or is in another directory than its row names; or a row names no member. `xtask` reads the matrix from the table in `docs/01-architecture.md`, so the document is its only copy |
| `headers` | A `.rs` file, script (`.sh`, `.ps1`, `.py`, or a `Makefile`), or workflow doesn't start with the Apache-2.0 header (ADR-0004), after a shebang line if it has one, or has it changed. Markdown, TOML, JSON and JSONC data, fixtures, and fuzz seeds are exempt |
| `unsafe` | `[workspace.lints]` doesn't set `unsafe_code = "forbid"`; a member lacks `[lints] workspace = true`, sets lints of its own, or isn't on edition 2024; a crate root (the root of any target but a test, benchmark, or example) lacks `#![forbid(unsafe_code)]`; the `unsafe` keyword, `asm!`, `global_asm!`, or `naked_asm!` appears anywhere in a `.rs` file, including doc examples and the Markdown a crate includes as docs with `include_str!`, which the compiler's lint doesn't see; the `unsafe_code` lint is named anywhere but in a `deny` or `forbid` list; or a `#[path]` or `include!` names anything but a relative `.rs` file inside the crate |
| `features` | A ticked task in `docs/roadmap.md` belongs to no feature in `docs/features.jsonc`, a feature's `ticked` list disagrees with the roadmap, a feature names a task the roadmap lacks or misses a field, or a roadmap line looks like a task but doesn't parse |
| `fmt` | `cargo fmt --all --check` finds unformatted code |
| `clippy` | `cargo clippy --workspace --all-targets --offline --locked -- -D warnings` warns, or, when a member declares a `dev` feature, the same command with `--features dev` warns |
| `doc` | `cargo doc --workspace --no-deps --offline --locked` warns, with `RUSTDOCFLAGS="-D warnings"`, or, when a member declares a `dev` feature, the same command with `--features dev` warns |
| `test` | `cargo test --workspace --offline --locked` fails, or, when a member declares a `dev` feature, the same command with `--features dev` fails; the second runs even when the first fails |

`unsafe` uses a small Rust lexer of its own, so the word in a comment or a string doesn't count,
and the word in a doc example does. Edition 2024 matters to it because that edition requires the
`unsafe` keyword on `#[no_mangle]`, `#[export_name]`, `#[link_section]`, and extern blocks, which
earlier editions accept without it. So that it reads what the compiler reads, `unsafe` also
fails on a source file that is a symbolic link, a target whose root isn't a `.rs` file inside its
package, and a macro that gives a module its attributes from a fragment or calls a macro it is
given.

The five source checks skip `tests/fixtures/`, `fuzz/corpus/`, and `xtask/tests/fixtures/`, which
hold data. The fixture workspaces of `xtask`'s own tests break the rules on purpose.

`clippy`, `doc`, and `test` each run their command twice, the second time with `--features dev`,
which turns on the `dev` feature of each member that declares one ("Feature flags" in
`docs/01-architecture.md`). The first run checks the crates as they ship. The second lints and
documents the code `dev` adds, as docs.rs documents a crate that lists `dev` in
`[package.metadata.docs.rs]`, and runs the tests that need it, such as storage's
`op_counts::memtable_insert_allocations`, which reads the memtable's node counts. The second
commands came with M4.3, which added storage's `dev` feature. Each runs even when the first fails,
but only when `cargo metadata` lists a member with a `dev` feature, because cargo rejects a
feature that no member declares; the fixture workspaces of `xtask`'s tests have none.

## The fuzzer

Built in M0.7 as this section describes: the driver, the `json` and `jsonc` targets, and
`cargo xtask fuzz-smoke`. Each later decoder's task adds its target and seeds, and M8.1 runs every
target for at least an hour. The `softshell-fuzz` crate in `fuzz/` is a binary with three modules:
`targets`, a table of targets, each a function from bytes to `Result` that calls one decoder;
`mutate`, which makes the inputs; and `driver`, which runs them. `xtask` runs it as
`cargo run --release --offline --locked -p softshell-fuzz -- <args>`.

- Each target first runs every seed in `fuzz/corpus/<target>/` unchanged, in file-name order. A
  target with no seeds stops the run with an error. Then each input is a random seed with 1–16
  random mutations: bit flips; inserted bytes, random or copied from the input, and deleted ones;
  splices of two seeds; changed length fields, where a varint or a fixed-width integer of 1, 2,
  4, or 8 bytes moves up or down by 1–16; and boundary integers such as 0, 255, 65,535, and
  `u64::MAX`, written over a fixed-width field or inserted as a varint or as decimal text. No
  mutation makes an input longer than 64 KiB.
- Mutations come from a PCG32 seeded by `--seed`, on a stream that the target's name picks, so a
  run replays exactly, and `--target <t>` replays what `<t>` did in a run of every target. Without
  `--seed`, the seed comes from the clock, and the first line of each target's output names it.
- Each input runs on a worker thread inside `std::panic::catch_unwind`. The driver waits at most
  2 seconds for its outcome; an input that takes longer counts as a hang. A hang ends the run,
  because the worker is still running that input and a thread can't be stopped from outside; the
  process ends it by exiting.
- Each target stops at its first finding. The failing input goes to
  `fuzz/crashes/<target>/<panic|hang|error>-<hash>.bin`, where `<hash>` is the input's FNV-1a
  hash in 16 hex digits, and the output names the file. Git ignores `fuzz/crashes/`. Copying a
  minimized version into `fuzz/corpus/<target>/` keeps it as a regression seed, which `--secs 0`
  reruns with no mutations.
- Before each input, the driver overwrites `fuzz/crashes/<target>/last-input.bin`, so an abort,
  such as a stack overflow or running out of memory, still leaves the input that caused it. The
  driver removes the file when the target's run ends, so it is there only after an abort.
- The fuzzer can't count allocations: a counting allocator needs `unsafe impl GlobalAlloc`, which
  ADR-0003 forbids. `Limits` checks in every decoder (ADR-0017) bound allocations instead.
- A target that can check its own answer does: a decoder re-encodes and compares, keycode checks
  its order against the value comparison, SLZ decompresses its own output, and framing reads its
  own files. `json` and `jsonc` read the input as UTF-8, with each invalid byte replaced by U+FFFD.
  Each parsed value must write as compact JSON that reads back identical and writes the same text
  again. Tight limits (depth 4,
  4,096 bytes, strings of 16 bytes, 8 entries, keys of 256 bytes, and 4,096 decompressed bytes)
  may only turn a value into a limit error. And `jsonc` must read every text that JSON accepts as the same value. `sdoc` decodes
  the bytes as they are. Whatever decodes must encode to the same bytes, the same tight limits may
  only turn a value into a limit error, and `sdoc::field` must give each top-level field of a
  decoded object as `decode` read it, and no field the object lacks. `keycode` decodes the bytes as
  a key. A key that decodes must encode to the same bytes, and the same tight limits may only turn
  it into a limit error. Each of its first 16 values, encoded alone in its order, must compare with
  the others of that order, and with one value of each type, as the values compare. `slz`
  decompresses the bytes as a stream, and the tight limits may only turn its output into
  `TooLarge`. What decompresses must compress to a stream that decompresses back to it, and so
  must the input itself, read as bytes to compress, which tries the encoder on every input. Each
  stream `compress` writes must be within the size bound it documents, and must decompress under
  a limit of exactly its input's length. `framing` reads the bytes as a framed file, as the last
  file of a log and as an earlier one. Both must read the same records and stop at the same
  offset, an earlier file's damage must be the last file's as `Corruption`, and a `TornTail` must
  be in the last block. The records read must frame to the file's bytes up to where the reader
  stopped, and the input itself, framed as one record and as its two halves, must read back.
  `wal_segment` reads the bytes as a WAL segment: the segment its header names, after the sequence
  number right before its first batch, so a valid segment gets past those checks to its batches.
  Read as the newest segment and as an earlier one, it must replay the same batches and stop at
  the same error. The one exception is the earlier segment's damage to the framing, or its missing
  header when it is empty, where the newest may end in a torn tail that runs to the file's end.
  Tight limits may only stop the replay sooner, with a `Limit` error. The header and the batches
  replayed must frame to the file's bytes up to where the replay stopped. `wal_batch` decodes the
  bytes as one batch record. What decodes must encode to the same bytes, and its operations must
  rebuild an equal batch. Tight limits may only turn a batch into a limit error, or give one in
  place of the defaults' error. And a batch built from the input's two halves, a put, a delete,
  and a put of an empty value, must encode and decode back, which tries the writer on every input.
  `sst_block` decodes the bytes as a block's contents after decompression, three times: as a data,
  an index, and a metaindex block. Tight limits may only turn a block into a limit error, or give
  one in place of the defaults' error. A cursor over a block that decodes must walk its entries
  forward, each key after the one before in the block's order, with no tombstone in a data block
  holding a value. It must walk the same entries backward and find each one by seeking its key, and
  the entries, added to a new block, must give the input again. `sst_footer` decodes the bytes as
  a footer, and their start as a block handle, and whatever decodes must encode to the same bytes.
  `sst_file` opens the bytes as a whole SST file and reads every entry. Tight limits may only turn
  the read into a `Limit` error. A file that reads must hold one or more entries, in order, the
  last one the largest key its properties give, and reading backward must give the same entries.
  For the first 256 entries, `get` with the entry's key and sequence number must find what a search
  of the entries finds, or nothing when the filter rules the key out: a damaged filter can drop a
  key without the reader noticing. Two ranges, read from each end, must give the entries within
  their bounds. And the entries, written again by the writer, must read back the same, which tries
  the writer on every file that reads. `manifest` replays the bytes as a whole manifest of the
  database its header names, or of a fixed database when the first record isn't a header. Tight
  limits may only turn the replay into a `Limit` error. In a manifest that replays, the header
  and each edit replay applied, decoded and encoded again, must frame to the file's bytes up to
  where the replay stopped, because each edit has one encoding. And the version set it builds,
  written as the snapshot that starts a new manifest, must replay to the same set, as it must when
  the database reopens or the manifest rotates. `current_file` decodes the bytes as `CURRENT`, and
  `identity_file` as `IDENTITY`. Whatever decodes must encode to the same bytes, and the manifest
  number that `CURRENT` names must read back from its file name. Read from a folder, which reads at
  most 129 bytes of `CURRENT` and 64 of `IDENTITY`, each file must give what decoding all of it
  gives: the same answer for `CURRENT`, and for `IDENTITY` the same ID or the same kind of
  corruption, since a longer file's error counts only the bytes read.
- `--secs` sets the time each target spends on mutated inputs after its seeds: 60 by default, and
  0 for the seeds alone. Without `--target`, every target runs in turn. The fuzzer exits with code
  0 when nothing was found, 1 for a finding or a run that couldn't go on, and 2 for a command line
  it doesn't understand, which `cargo xtask fuzz-smoke` passes on.

| Target | Decoder | Task |
| :- | :- | :- |
| `json`, `jsonc` | JSON and JSONC parsing | M0.7 |
| `sdoc` | SDOC decoding, and `sdoc::field` | M2.1 |
| `keycode` | keycode decoding, and the order of what decodes | M2.2 |
| `slz` | SLZ decompression | M2.3 |
| `framing` | Record framing in WAL and manifest files | M2.4 |
| `wal_segment`, `wal_batch` | WAL segment replay, and write-batch decoding | M3.1 |
| `sst_block`, `sst_footer`, `sst_file` | SST block, footer, and whole-file readers | M3.4 |
| `manifest`, `current_file`, `identity_file` | Manifest version edits, `CURRENT`, and `IDENTITY` | M3.5 |
| `catalog_entry` | Catalog-entry decoding | M5.4 |
| `query_doc` | The query-document parser | M6.1 |
| `update_doc` | The update-document parser | M6.4 |
| `repl_line` | A REPL line, from JSONC to a command | M6.7, extended by M7.5 |

## Crash runs

Built in M3.8 as this section describes; M4.4 added the integrity check to the verifier.
`bench/` holds the `crash-workload` binary, because only `softshell-bench` and
`softshell-fuzz` may depend on every crate. It opens a database over `OsVfs` and runs the
deterministic workload of a seed until it is killed: commits of one to eight puts and deletes
over 400 keys, all under `SyncPolicy::Always`, with an explicit flush about once in 64 steps and
a close and reopen about once in 256. A commit switches to a new memtable once the active one
holds 16 KiB of keys and values, so the flush thread writes an SST file about every 30 commits
while later commits run. Since M4.1 it also opens with `BackgroundMode::Threads`, a level-0
compaction trigger of 2, a 32 KiB level 1, and 16 KiB compaction output files, so compactions run
while commits do: level 0 compacts at every second flush, and level 1, smaller than the
workload's live keys, compacts into level 2. After each commit returns, it prints
`ack <sequence>`, the commit's last sequence number, and flushes standard output.

`OsVfs` is built on Linux only until M1.3 and M1.4 build it on macOS and Windows. Until then, on
those systems, a run or a verification of `crash-workload` exits with code 1, creates nothing,
and prints `error: crash runs need OsVfs, …`. So `cargo xtask crash` there reports its first round
as a finding whose reason is that message (ADR-0022, Linux gates on `OsVfs` outside
`softshell-platform`).

- `cargo xtask crash [--minutes <n>] [--seed <s>]` builds `crash-workload` in release mode, then
  repeats rounds until `<n>` minutes are up (5 by default), and runs at least one, so
  `--minutes 0` runs exactly one. The first round's seed is `<s>`, from the clock when `--seed` is
  missing, and each later round's is one more; the first line of the output names `<s>`. Each
  round starts `crash-workload` on a fresh directory, kills it after a delay of 0–999 ms that
  its seed picks, with `std::process::Child::kill` (`SIGKILL` on Unix, `TerminateProcess` on
  Windows), and reads every `ack` it printed, ignoring a last line the kill cut short. Then it
  copies the directory and runs `crash-workload --verify` on the copy with the last
  acknowledged sequence number, or 0 for none. Verifying writes to the database, and the copy
  keeps the original as the kill left it.
- The verifier reopens the database and checks that it holds exactly the workload's state after
  the last acknowledged commit, or after the one after it, which may have become durable before
  the kill stopped its `ack`: in a forward scan, a reverse scan, and a read of each of the 400
  keys. Then it requires `Storage::check` to find no problem in the database's files, and checks
  that the database takes a new commit and keeps it across a reopen.
- A round is a finding when the verifier fails, or when `crash-workload` ends before its kill. A
  finding moves the directory the kill left to `<target>/crash-findings/<seed>/`, where
  `<target>` is cargo's target directory, `target/` unless `CARGO_TARGET_DIR` names another. It
  then prints the seed and the verifier's reason, and exits with code 1. Rounds work in
  `<target>/crash-runs/<seed>/`, which each passing round removes. A run prints its counts every
  30 seconds, and a passing one ends with
  `== crash: passed: <k> kills, <c> acknowledged commits, none lost`.
- `--ack-early` is the runner's self-test. It passes `--ack-early` to `crash-workload`, which then
  prints each `ack` before its commit runs and pauses 20 ms, so a kill in the pause loses an
  acknowledged commit, and the run must report a finding.
- `cargo xtask crash --exhaustive [--seed <s>]` runs the crash-point tests
  (`crates/storage/tests/crash_points.rs`, and from M7.4 `crates/softshelldb/tests/crash.rs`) with
  `SOFTSHELL_CRASH_POINTS=all`, and `SOFTSHELL_SEED=<s>` when `--seed` is given, so they crash
  `FaultVfs` at every sync point instead of a seeded sample of 64. `--minutes` and `--ack-early`
  don't go with it.
- Process kills catch what `FaultVfs` can't, such as real file handles, the OS page cache, and
  lock release when a process dies. They don't simulate a power loss; `FaultVfs` does.

## Benchmarks

Built in M4.5 as this section describes: the harness and the storage workloads. M5.3, M6.5, and
M7.2 add theirs. The `softshell-bench` crate in `bench/` runs workloads in release mode:
`cargo xtask bench [<filter>] [--check]` runs
`cargo run --release --offline --locked -p softshell-bench --bin softshell-bench -- [--check] [-- <filter>]`.
`--bin` picks the benchmark program over `crash-workload`, and the `--` before the filter keeps a
filter that starts with `-` a filter.

- A filter selects every workload whose name contains it. A filter that matches none is a command
  line not understood: the program lists the workloads and exits with code 2, which `xtask` passes
  on.
- Each workload warms up with one run whose results are dropped, then runs 10 times, and reports
  the median of the runs' medians, p95s, and p99s, the median throughput, and for storage
  workloads the median write and space amplification. Results print as a table and go to
  `<target>/bench/<workload>.json` with each run's numbers and the machine's description: the CPU
  model, threads, memory, OS, kernel, CPU frequency governor, and load average. A run also prints
  that description first, because a high load average means other work shared the machine and
  the timings are noisy. `<target>` is cargo's target directory, `target/` unless
  `CARGO_TARGET_DIR` names another.
- Every run works on the real file system, through `OsVfs`, in `<target>/bench/work/<workload>/`,
  which the harness removes when the workload ends, even after an error. On macOS and Windows,
  where `OsVfs` isn't built until M1.3 and M1.4, the program runs no workload: it prints
  `error: the benchmarks need OsVfs, …` and exits with code 1 (ADR-0022).
- Data comes from seeded generators, never from a download. Keys are 16 hexadecimal digits, in
  sorted order or scattered (an index times an odd constant, so neighboring indexes land far
  apart). Values are 100 bytes: 50 random bytes and a copy of them, so block compression stores
  them in about half their size. Each run seeds its generators with its number, so the runs see
  different data, and every invocation of `cargo xtask bench` sees the same data. YCSB-style
  workloads pick keys with a Zipfian distribution (a few keys get most of the traffic) of skew
  0.99, as YCSB does. Documents with skewed tags come with M6.5, and graphs whose node degrees
  follow a power law with M7.2.
- Each budget in `docs/00-overview.md` has one workload: `point_read_cached`, `random_write`,
  `bulk_load_sorted`, `recovery_64mib_wal`, `amplification`, and `crc32c` (M4.5);
  `durable_commits` (M5.3); `indexed_find_1m` (M6.5); and `graph_two_hop` (M7.2).
  YCSB-style workloads A, B, C, E, and F (from the Yahoo! Cloud Serving Benchmark) report numbers
  without a budget.

Each run of the M4.5 workloads does this, on one thread, under the default `StorageOptions`
unless the row says otherwise:

| Workload | Each run |
| :- | :- |
| `crc32c` | CRC-32C over a 64 KiB buffer 4,096 times, 256 MiB in all. The buffer stays in the CPU's level-2 cache, so the rate measures the checksum, not memory |
| `point_read_cached` | 1,000,000 reads of keys drawn uniformly from 250,000 (about 29 MB of keys and values), which preparation loaded, compacted into one level, and read once, so their blocks are in the 64 MiB block cache. It reports the block cache's hit ratio |
| `random_write` | 1,000,000 commits of one put each, a key drawn from 2^64 and a 100-byte value, under `SyncPolicy::Never`, into a new database, then a flush, which isn't timed. About 116 MB, so the 64 MiB memtable fills once |
| `bulk_load_sorted` | 2,000 commits of 1,000 puts each, keys in ascending order, under `SyncPolicy::Never`, into a new database, then a flush. Its rate is the 232 MB of keys and values over the time until the flush returns, when every byte is in an SST file |
| `recovery_64mib_wal` | Commits of 100 puts, with a 256 MiB memtable so none is flushed, until the WAL holds 64 MiB; then a close, and the next open, which alone is timed |
| `amplification` | 1,000,000 overwrites of keys drawn uniformly from the 1,000,000 that preparation loaded and compacted into the deepest level, under `BackgroundMode::Inline` and the default sizes scaled down 16 times: 4 MiB memtables and files, and a 16 MiB level 1 |

- `recovery_64mib_wal` closes the database instead of killing it, because a close syncs the WAL and
  flushes nothing, so the open does what it does after a crash: replays every segment into a
  memtable, flushes it to a level-0 SST file, writes a new manifest, and deletes the old segments.
  A crash could also leave a torn tail, which costs one partial record.
- `amplification`'s database holds about 116 MB of keys and values, which fills levels 1 and 2 as
  about 1.9 GB would under the default sizes; running at full size would take minutes a run.
  `BackgroundMode::Inline` makes every run do the same work for the same seed. Each run measures
  only its second half, once level 1 has filled. Write amplification is the bytes flushes and
  compactions wrote to SST files in that half over the bytes of keys and values its commits wrote;
  the WAL isn't counted. Space amplification is sampled every 20,000 commits of that half as
  `StorageStats::space_amplification`, the bytes of every level over the bytes of the deepest. The
  overwrites add no key, so the deepest level holds every key once, and the ratio is the
  database's size over its live data's. A run reports the median sample, and the largest.
- `random_write` and `bulk_load_sorted` also report, from each run's stats, the seconds commits
  spent slowed down or stalled by backpressure and the seconds flushes and compactions took, which
  show where the time of a missed write budget went.
- The YCSB-style workloads each load the same 250,000 keys as `point_read_cached` and run 200,000
  operations on keys the Zipfian generator picks: `ycsb_a` 50% reads and 50% updates, `ycsb_b` 95%
  reads and 5% updates, `ycsb_c` reads only, `ycsb_e` 95% scans of 1 to 100 keys and 5% inserts of
  new keys, and `ycsb_f` 50% reads and 50% reads that write the key back changed. Each read takes
  a new snapshot, so it sees the writes before it, and each write is one commit under
  `SyncPolicy::Never`.
- `random_write` also reports the share of the write path's CPU time spent on checksums and on
  memtable inserts, the measures whose thresholds reopen ADR-0003 (no `unsafe` code) and ADR-0016
  (checksums on every record and block), at 10% on checksums, and ADR-0009 (the memtable is a
  copy-on-write B-tree), at 30% on memtable inserts. After each run it repeats the run's commits
  without the engine: it times CRC-32C over each commit's WAL record, and inserts each commit into
  a memtable that starts over at 64 MiB as the engine's does, timing 10,000 at a time so the
  timer's own cost doesn't count. After each insert it replaces a published copy of the memtable,
  as the engine publishes one to readers after each commit. The copy shares the memtable's nodes,
  so each insert copies the nodes on its path and the replaced copy's old nodes are freed; an
  insert into a memtable that nothing else holds changes its nodes in place, and costs about a
  third as much. The checksums of the SST blocks that flushes and compactions
  wrote and read are estimated from their bytes, in the run's stats, at the rate CRC-32C runs over
  4 KiB blocks. Each share is reported over two wholes. The committing thread's time, the run's
  timed part, bounds throughput; its checksum share counts only WAL records, because the flush
  thread checksums SST blocks. The process's CPU time, on every thread, from the first commit until
  the flush returns, is read from `/proc/self/stat`, so that share is reported on Linux only.
- `bench/src/budgets.rs` declares each budget's limits once, with the row's "Budget" and "Target"
  cells. `budgets_match_overview` compares both cells and the task with the overview's Budgets
  table, and checks that every row measured in a task that the file covers has exactly one budget.
  `each_target_states_exactly_its_limits` checks that each limit, written as the overview writes
  it, such as `p50 ≤ 5 µs`, appears in its target, which states no other bound.
- `--check` checks the limits of every budget whose workload ran. It prints `pass` or `FAIL` with
  the measured value for each, ends with `== bench: budget limits passed: <n> of <n>` or
  `== bench: budget limits failed: <k> of <n>`, and exits with code 1 when any failed. It runs only
  on the reference machine, which it recognizes by `i7-11800H` in the first `model name` of
  `/proc/cpuinfo`; elsewhere it prints `bench: not the reference machine; budgets not checked` and
  exits with code 1 before running anything.
- CI runs no timed benchmark. The operation-count tests in each crate's `tests/op_counts.rs`, such as
  blocks read per point lookup, catch a slower algorithm on any machine (`docs/04-quality.md`).

## The soak test

M8.2 builds `cargo xtask soak --minutes <n>`, which runs a `soak` workload from `softshell-bench`
that mixes all three models, closes and reopens the database every 10 minutes, and samples memory,
open files, and compaction debt (data waiting to be compacted). On Linux, it reads memory from
`/proc/self/status` and counts files in `/proc/self/fd`; other OSes report compaction debt only.
It fails when the largest sample of the last quarter of the run is over 10% above the largest of
the second quarter, which shows growth that doesn't level off.

## CI

M0.8 builds `.github/workflows/ci.yml`, run on every pull request and every push to `main`:

| Runner | Runs |
| :- | :- |
| Linux x86_64 | `cargo xtask ci`; `cargo xtask fuzz-smoke --secs 30` from M0.7; `cargo xtask crash --minutes 5` from M3.8 |
| Linux aarch64, macOS aarch64, Windows x86_64 | `cargo xtask ci` |

- Each job checks out the code with `actions/checkout` and `persist-credentials: false`, lets
  rustup install the pinned toolchain from `rust-toolchain.toml`, and runs the same commands as a
  contributor runs locally.
- Fuzz smoke is a job of its own on the Linux x86_64 runner, so it runs, and reports a finding,
  even when `cargo xtask ci` fails. Its seed comes from the clock, and the log names it, so
  `cargo xtask fuzz-smoke --target <t> --seed <s>` replays a finding.
- One job's failure doesn't cancel the others, so a run reports every target that fails.
- Every action comes from the `actions` organization, pinned by full commit SHA with its release
  tag in a comment, as in `.github/workflows/codeql.yml`. Dependabot proposes updates to the pins.
- The workflow sets `permissions: contents: read` and uses no secret, so a pull request from a
  fork gains nothing by changing the workflow.
- M0.8 records the GitHub-hosted runner label for each target in the workflow's comments.

## The release workflow

M0.9 builds `.github/workflows/release.yml` and the root `Makefile` (ADR-0021, reserve the crate
names on crates.io). The workflow runs only on a `v<version>` tag, which the maintainer pushes
with `make release VERSION=v<version>`: `DRY_RUN=1` prints the tag and push commands instead of
running them, and `REMOTE=<name>` pushes to a remote other than `origin`. `docs/05-release.md`
gives the workflow's jobs and the secret they need.

M8.5 extends the workflow. It builds `softshell` alone
(`cargo build --release --locked -p softshell-cli`) on each target, fails if the binary is over
the 10 MB budget, and fails if `cargo tree -p softshell-cli -e features` shows the `dev` or
`fault-injection` feature. Publishing stays the maintainer's decision, because only the
maintainer pushes a tag; `xtask` itself never publishes.

## Invariants

1. `cargo xtask ci` exits with code 0 only when all nine checks pass, and runs all nine even when
   one fails.
2. `xtask` never reaches the network: every `cargo` command it runs has `CARGO_NET_OFFLINE=true`
   in its environment, and passes `--offline` when the command has that flag.
3. `softshell check` and `softshell stats` never change a file in the database directory.
4. `softshell` exits with the code its error's kind maps to.
5. Exporting a collection and importing the file into an empty collection gives the same
   documents.
6. A saved fuzz finding fails the same way when its target reruns it.
7. The crash runner reports a finding whenever an acknowledged commit is missing or the
   recovered state isn't one the workload passed through.
8. Every budget in `docs/00-overview.md` has exactly one benchmark workload.
9. Each guardrail check fails on a workspace that breaks its rule.

## Tests

| Invariant | Test | Task |
| :- | :- | :- |
| 1, 9 | `xtask/tests/checks.rs`: runs the built binary against one fixture workspace under `xtask/tests/fixtures/` per rule broken: a registry dependency, a forbidden layer edge, a missing header, a crate root without `#![forbid(unsafe_code)]`, `unsafe` in a doc example, and a ticked task with no feature. Each check must print its exact output, naming only the planted file, and `ci` on a fixture that breaks all five source checks must name each and still run the four cargo checks. The unit tests beside each check cover its other rules | M0.6 |
| 2 | `every_cargo_call_is_offline`: a unit test over every cargo command `xtask` runs: the four cargo checks, `cargo metadata`, the `cargo run` of `fuzz-smoke` (M0.7), and the `cargo build` and `cargo test` of `crash` (M3.8) | M0.6 |
| 3 | `check_leaves_directory_unchanged`: hashes every file before and after `softshell check` | M4.6 |
| 4 | `crates/cli/tests/exit_codes.rs`: runs the built binary (`env!("CARGO_BIN_EXE_softshell")`) against a corrupted database, a locked one, a bad command line, and a bad import line | M4.6, extended by M6.7 |
| 5 | `export_then_import_round_trips` | M6.7 |
| 6 | `saved_finding_replays` in `fuzz/src/driver.rs`, with a target that panics on one known input, the empty one: the input the fuzzer saves, kept as a seed, fails the same way with no mutations. `fuzz/tests/cli.rs` runs the built binary on copies of the real seeds | M0.7 |
| 7 | `crash_runner_catches_lost_ack` in `xtask/tests/crash.rs`: runs `cargo xtask crash --ack-early`, whose workload prints each `ack` before its commit runs, and requires a finding and the directory it saves. The unit tests beside `crash-workload` check each verdict of `--verify` on databases built over `MemVfs`: lost commits, part of a commit, a state past the commit after the last `ack`, a wrong value, and a database that doesn't open. `bench/tests/crash_workload.rs` kills the built binary and verifies what it left. The tests that kill a workload run on Linux only until `OsVfs` is built on macOS and Windows; there, `bench/tests/crash_workload.rs` checks that a run and a verification exit with code 1 and say they need `OsVfs` (ADR-0022) | M3.8 |
| 8 | `budgets_match_overview` in `bench/src/budgets.rs`: compares each budget's row, target, and task with the overview's Budgets table, and requires exactly one budget for each row of a task the file covers. `each_target_states_exactly_its_limits` checks the limits against the target's text, and `every_budget_has_a_workload` that each names one workload | M4.5 |

The graph commands get end-to-end tests in `crates/cli/tests/graph.rs` (M7.5), and M8.1 records
each fuzz target's run time and findings in its task note.
