# softshellDB: guide for coding agents and contributors

softshellDB is an embedded NoSQL database engine in Rust for key-value, document, and graph data,
over one crash-safe storage engine (ADR-0001, one engine for three models). Every contributor,
person or coding agent, follows this guide and the rules in [`.claude/rules/`](.claude/rules).

What is built is reported only in the roadmap's ticks, the "Status" section of `README.md`, and
`docs/features.jsonc`. The crates and commands below are planned until the roadmap task named next
to each one is ticked: check before assuming any of them exists.

## Finding the next task

Work from the top of [`docs/roadmap.md`](docs/roadmap.md). The next task is the first unticked one
whose `Depends` tasks are all ticked and whose milestone's decisions are `Accepted` in
[`docs/decisions.md`](docs/decisions.md). Skip a task whose remaining check needs an OS you can't
run, and leave its `⏳ needs <OS>` line in place. `/next-task` does this for you.

## Read before working

| If you are touching… | Read first |
| :- | :- |
| Anything | [`docs/00-overview.md`](docs/00-overview.md), then [`docs/01-architecture.md`](docs/01-architecture.md) |
| `Cargo.toml`, `Cargo.lock`, or a new crate | [`docs/02-dependency-policy.md`](docs/02-dependency-policy.md) and the dependency matrix in `docs/01-architecture.md` |
| OS behavior, syncing, locking, or paths | [`docs/03-platforms.md`](docs/03-platforms.md) |
| Tests, fuzzing, crash tests, benchmarks, or CI | [`docs/04-quality.md`](docs/04-quality.md) |
| Versions, on-disk formats, or releases | [`docs/05-release.md`](docs/05-release.md) and [`CHANGELOG.md`](CHANGELOG.md) |
| `crates/core` | [`docs/subsystems/core.md`](docs/subsystems/core.md) |
| `crates/platform` | [`docs/subsystems/platform.md`](docs/subsystems/platform.md) |
| `crates/codec` | [`docs/subsystems/codec.md`](docs/subsystems/codec.md) |
| `crates/storage` | [`docs/subsystems/storage-engine.md`](docs/subsystems/storage-engine.md) |
| `crates/txn` | [`docs/subsystems/transactions.md`](docs/subsystems/transactions.md) |
| `crates/expr` | [`docs/subsystems/expressions.md`](docs/subsystems/expressions.md) |
| `crates/documents` | [`docs/subsystems/documents.md`](docs/subsystems/documents.md) |
| `crates/graph` | [`docs/subsystems/graph.md`](docs/subsystems/graph.md) |
| `crates/softshelldb` | [`docs/subsystems/facade.md`](docs/subsystems/facade.md) |
| `crates/cli`, `xtask`, `bench`, `fuzz`, `.github/workflows/`, or the `Makefile` | [`docs/subsystems/cli-and-tools.md`](docs/subsystems/cli-and-tools.md) |
| Why something is the way it is | [`docs/decisions.md`](docs/decisions.md) |
| What users get | [`docs/features.jsonc`](docs/features.jsonc) |

## Workspace map

| Directory | Package | What goes there | Created in |
| :- | :- | :- | :- |
| `crates/core` | `softshell-core` | Byte readers, varints, errors, limits, checksums, hashes, IDs, clock, logging, metrics, CLI parser, test harness | M0.1, filled in M0.2–M0.4 |
| `crates/platform` | `softshell-platform` | The `Vfs` trait and its OS, in-memory, and fault-injecting implementations; all platform `cfg`, except ADR-0022's Linux gates on `OsVfs` in `bench/` and `xtask/tests/crash.rs` | M0.1, filled in M1.1–M1.5 |
| `crates/codec` | `softshell-codec` | `Value`, JSON, SDOC, keycode, SLZ, record framing, typed conversions | M0.1, filled in M0.5 and M2.1–M2.5 |
| `crates/storage` | `softshell-storage` | The LSM storage engine | M0.1, filled in M3 and M4 |
| `crates/expr` | `softshell-expr` | Query documents, the evaluator, update operators | M0.1, filled in M6.1 and M6.4 |
| `crates/txn` | `softshell-txn` | Keyspaces, snapshots, write transactions | M0.1, filled in M5.1–M5.3 |
| `crates/documents` | `softshell-documents` | Collections, `find`, secondary indexes, the planner | M0.1, filled in M6.2–M6.5 |
| `crates/graph` | `softshell-graph` | Nodes, edges, traversals, shortest paths | M0.1, filled in M7.1–M7.3 |
| `crates/softshelldb` | `softshelldb` | The facade: `Database`, the catalog, the model APIs | M0.1, filled in M5.4, M5.5, M6.6, and M7.4 |
| `crates/cli` | `softshell-cli` | The `softshell` binary | M0.1, filled in M4.6, M6.7, and M7.5 |
| `xtask` | `xtask` | `cargo xtask` checks and runners | M0.1, filled in M0.6, M0.7, M3.8, M4.5, and M8.2 |
| `bench` | `softshell-bench` | Benchmark workloads and the `crash-workload` binary | M0.1, filled in M3.8, M4.5, M5.3, M6.5, M7.2, and M8.2 |
| `fuzz` | `softshell-fuzz` | Fuzz targets; seeds in `fuzz/corpus/<target>/` | M0.1, filled in M0.7 and each decoder's task |

A crate depends only on the crates its row of the dependency matrix in
`docs/01-architecture.md` lists (ADR-0005, layered crates).

## Rules that are never bent

1. **No third-party crates.** Add nothing from outside the workspace to any dependency table
   (ADR-0002, first-party dependencies only). If you think one is needed, stop and ask, as
   [`.claude/rules/dependencies.md`](.claude/rules/dependencies.md) describes.
2. **No `unsafe` code.** Every crate forbids it (ADR-0003). Never remove `#![forbid(unsafe_code)]`
   or weaken the workspace lint.
3. **Never lose an acknowledged commit.** A change to `storage`, `txn`, or `platform` keeps the
   crash tests passing and answers the storage review checklist in `docs/04-quality.md`.
4. **Hostile input never panics.** Every decoder checks sizes against `Limits` before it
   allocates and has a fuzz target (ADR-0017).
5. **Format changes are versioned.** A change to what is written to disk bumps the format's
   version and adds fixtures (ADR-0016).
6. **Report honestly, and commit only when asked.** Say which checks you ran and their real
   results. Stage and commit only when the user asks, and push only when asked for that too
   ([`.claude/rules/commits.md`](.claude/rules/commits.md)).

## Rules by kind of work

| Work | Rule |
| :- | :- |
| Rust code and manifests | [`.claude/rules/rust.md`](.claude/rules/rust.md) |
| Tests | [`.claude/rules/testing.md`](.claude/rules/testing.md) |
| Dependencies | [`.claude/rules/dependencies.md`](.claude/rules/dependencies.md) |
| Docs, the roadmap, decisions, and specs | [`.claude/rules/roadmap-and-docs.md`](.claude/rules/roadmap-and-docs.md) |
| Any text people read | [`.claude/rules/writing.md`](.claude/rules/writing.md) |
| Commit messages and pull requests | [`.claude/rules/commits.md`](.claude/rules/commits.md) |
| Working with the user on a change | [`.claude/rules/pair-programming.md`](.claude/rules/pair-programming.md) |

## Checks

Run `cargo xtask ci` before every pull request, and the other commands in "Checks" in
[`CONTRIBUTING.md`](CONTRIBUTING.md) when your change calls for them. `cargo xtask <check>`, such
as `cargo xtask headers`, runs one check alone.
