# 02 — Dependency policy

The policy is [`.claude/rules/dependencies.md`](../.claude/rules/dependencies.md). It says what
counts as a dependency, when a package is first party, the four reasons that can make a
third-party package impossible to avoid, and how to ask for an exception. This document keeps only
what that rule leaves to the project: the register of build-or-buy decisions and the approved
exceptions.

In short, ADR-0002 (first-party dependencies only) makes `jabbott-iii` the only allowed publisher,
on crates.io and on GitHub, and the workspace starts with no dependency from outside itself. The
Rust toolchain, the standard library, the OS, and the GitHub Actions published by the `actions`
and `github` organizations are the Platform, not dependencies.

## Approved exceptions

None. A request goes on its GitHub issue with the evaluation that "Ask before you add one" in the
rule lists. An approved package gets a row here in the same change that adds it, giving its exact
name and version, the reason it is impossible to avoid, the date the user approved it, and the
one module that wraps it.

## Build-or-buy register

Each row is a need the project has, and what fills it. "Port" means code from this repository's
own history at commit `0460966`, from before the reset, reviewed against the current rules in the
task named.

| Need | Decision | Task | Why |
| :- | :- | :- | :- |
| File I/O, positional reads, syncing, locking | Standard library | M1.1–M1.4 | `File::try_lock`, `FileExt`, `sync_data`, and `sync_all` cover it without `unsafe` (ADR-0003, no `unsafe` code) |
| OS randomness, for non-secret IDs | Standard library | M1.2, M1.4 | `/dev/urandom` through `std::fs` on Linux and macOS; seeds drawn from `RandomState` on Windows, where the standard library has no stable random API |
| CRC-32C | Port | M0.3 | Safe Rust ran at 1.56–1.59 GB/s on the reference machine on 2026-12-02; `nadir-core` has only the IEEE CRC-32 |
| Hashes for bloom filters and in-memory maps | Port | M0.3 | `fnv1a64` is part of the SST format and must never change with someone else's release |
| Deterministic random numbers (PCG32) | Port | M0.3 | Tests and the fuzzer need seeded, reproducible streams |
| Byte readers, varints, error types, and `Limits` | Port | M0.2 | No first-party crate has them |
| IDs, clock, civil time, logging, metrics, and the CLI parser | Port | M0.4 | `nadir-core` 0.4.0 has a logger, a CLI parser, and civil time, but its API follows a game engine's needs |
| Property-test harness and fuzzer | Port, then extend | M0.4, M0.7 | `proptest`, `quickcheck`, and `cargo fuzz` are third party; ADR-0018 (our own test tools) |
| JSON and JSONC | Port | M0.5 | `nadir-codec`'s parser exists, but the crate also brings PNG, audio, and level decoders the engine never calls |
| Binary documents (SDOC) and order-preserving keys (keycode) | Build | M2.1, M2.2 | Formats this engine defines and versions (ADR-0013, the value model and its encodings) |
| Block compression | Build: SLZ | M2.3 | `nadir-codec`'s KLZ would put a game engine in charge of a stored format (ADR-0016, every format versioned) |
| Conversions between Rust types and `Value` | Build: `ToValue`, `FromValue`, `record!` | M2.5 | `serde` is third party |
| Benchmarks | Build: `softshell-bench` and `cargo xtask bench` | M4.5 | `criterion` is third party |
| Async runtime | None | — | ADR-0019 (standard-library threads only) |
| Cryptography: encryption at rest, TLS | None | — | ADR-0020 (no encryption at rest) and ADR-0001 (no network server); a need would go through the exception process |
| Code coverage | None yet | — | `cargo llvm-cov` is third party; rustup's `llvm-tools` component would first have to join the Platform (backlog in `docs/roadmap.md`) |
| Mutation testing | None yet | — | `cargo mutants` is third party |
| CI actions | Platform: `actions/*`, pinned by full commit SHA | M0.8 | `.claude/rules/dependencies.md` lists them as Platform |

## Checks

- `cargo xtask deps`, from M0.6, fails when `Cargo.lock` lists a package from outside the
  workspace that `xtask/deps-allowlist.txt` doesn't list, or a manifest names a Git or registry
  dependency. The allowlist starts empty, and an approved exception is added to it and to the
  table above in one change.
- `cargo xtask layers`, from M0.6, fails when a crate depends on a workspace crate that its row of
  the dependency matrix in `docs/01-architecture.md` doesn't allow.
- No check reads the `uses:` lines in `.github/workflows/`. Read them whenever a workflow changes,
  as `.claude/rules/dependencies.md` says.
