# 05 — Versioning and release

This document says what a release contains, how versions are numbered, how on-disk formats stay
compatible, and how a release is made. M0.9 built the release workflow that publishes the crates,
M8.5 adds the rest of the pipeline, and the maintainer starts every release by hand.

## What gets released

| Artifact | Where | Built by |
| :- | :- | :- |
| The crates: `softshelldb`, the `softshell-*` libraries it depends on, and `softshell-cli`, which installs the `softshell` command | crates.io | The release workflow's `crates` job (M0.9) |
| The `softshell` binary | GitHub Releases: `.tar.gz` for Linux and macOS, `.zip` for Windows, with a `SHA256SUMS` file computed by the runner's `sha256sum` | The release workflow, one job per target (M8.5) |

`xtask`, `softshell-bench`, and `softshell-fuzz` set `publish = false`; every other workspace member
is published.

## Build profiles

| Profile | Used for | Settings |
| :- | :- | :- |
| `dev` | Everyday builds and tests | Cargo's defaults |
| `release` | Published crates and the `softshell` binary | Cargo's defaults plus `lto = "thin"` and `codegen-units = 1`, kept because they made CRC-32C and cached point reads faster in M4.5's benchmarks on the reference machine |
| `xtask` | The `xtask` binary | Inherits `dev` with `opt-level = 3`, so checks over the whole workspace run fast |

No profile turns on the `dev` or `fault-injection` features, and overflow checks stay on in `dev`.

## Crate names

- The facade publishes as `softshelldb`. The lower crates publish as `softshell-core`,
  `softshell-platform`, and so on.
- M0.9 reserves the 10 names by publishing each crate as an empty 0.1.0 crate (ADR-0021, reserve
  the crate names on crates.io). The bare name `softshell` belongs to an unrelated crate, so the
  command installs from `softshell-cli`.

## Version numbers

- Every published crate shares one version, set in `[workspace.package]`.
- Version 0.1.0 of every published crate is M0.9's empty placeholder, so the first version with
  code is 0.1.1 or later.
- Versions follow Semantic Versioning. Before 1.0, a minor version (`0.x`) may break the Rust API
  and a patch version (`0.x.y`) may not.
- The minimum supported Rust version is the pinned toolchain, 1.100.1. Raising it is a
  minor-version change and a commit of its own.
- A break in the public API of `softshelldb` or in an on-disk format needs an ADR in
  `docs/decisions.md` and a `BREAKING CHANGE:` trailer in its commit.

## On-disk format compatibility

On-disk formats have versions of their own, separate from the crates (ADR-0016, every format
versioned with fixtures kept):

| Format | Magic or marker | First version | Task |
| :- | :- | :- | :- |
| WAL segment (`*.wal`) | `SWAL`, in the segment header | 1 | M3.1 |
| SST file (`*.sst`) | `SSST`, in the footer | 1 | M3.4 |
| Manifest (`MANIFEST-*`) | `SMAN`, in its first record | 1 | M3.5 |
| `CURRENT` | The first line, `softshell CURRENT 1` | 1 | M3.5 |
| `IDENTITY` | `SIDN` | 1 | M3.5 |
| Record framing of the WAL and the manifest | The WAL's and the manifest's own versions | 1 | M2.4 |
| SDOC value encoding | A version byte, `0x01` | 1 | M2.1 |
| SLZ compressed block | The compression type in each SST block's trailer, and the SST format version | 1 | M2.3 |
| keycode and the value order | The manifest's `formats` field | 1 | M2.2 |
| Catalog entries | A `version` field | 1 | M5.4 |
| Each model's key layout | The `layout` field of its catalog entry | 1 | M6.2, M7.1 |

- Any change to what a format writes bumps its version and keeps a reader for every supported old
  version, or rejects the old version with an error that names it. The change adds fixtures for
  the new version under `tests/fixtures/<format>/v<N>/` and seeds for its fuzz target.
- A database records the format versions it uses in its manifest. Opening one that uses a version
  newer than the running build is an error that names the version.
- Before 1.0, a release may drop formats older than the previous release's, if its notes say so
  and `softshell export` from the previous release can move the data as JSON Lines.
- From 1.0, every 1.x release reads every format that 1.0 wrote.

## Release process

The maintainer makes every release; a coding agent never tags, publishes, or pushes one
(`.claude/rules/commits.md`).

1. `main` passes CI on every target, and the per-OS checklist in `docs/03-platforms.md` ran on
   each OS for this commit.
2. The maintainer updates the version in `[workspace.package]`, in each entry of
   `[workspace.dependencies]` (crates.io needs a version on a path dependency), and in
   `CHANGELOG.md`, in an ordinary pull request.
3. On the merged commit, the maintainer runs `make release VERSION=v<version>`. The root
   `Makefile` checks that the version is `[workspace.package]`'s and that `HEAD` is on the
   remote's `main`, then tags `HEAD` and pushes only that tag. With `DRY_RUN=1` it prints the tag
   and push commands instead of running them.
4. The release workflow, `.github/workflows/release.yml`, runs only on `v*` tags:
   1. **`gate`** checks that the tag names the workspace's version and is on `main`, and runs
      `cargo fmt --all --check`, Clippy, and the tests with the flags in `CONTRIBUTING.md`.
      M8.5 adds `cargo xtask ci`.
   2. **`crates`**, in the `crates-io` environment, runs `cargo publish --workspace --locked`
      with `CARGO_REGISTRY_TOKEN`. Cargo packages and builds every crate from its package
      before it uploads any, then publishes them in the order of their dependencies. A crate
      whose version crates.io has already is left out, so a failed attempt can run again.
      crates.io takes 5 new crates at once, then one each 10 minutes: an attempt it stops with
      `status 429` waits 10 minutes and tries again, up to 15 times. The first release, of 10 new
      crates, takes about 50 minutes; later ones publish new versions, which crates.io takes 30
      at once.
   3. M8.5 adds jobs that build the `softshell` binary for each target, write `SHA256SUMS`, and
      create the GitHub release with the binaries and the release notes.
5. Nothing in `xtask` uploads, publishes, or reads a secret.

For the 0.1.0 placeholders of M0.9, steps 1 and 2 didn't apply: no CI workflow or changelog
existed yet. The per-OS checklist in step 1 can't run in full before M8.3, because its steps need
`cargo xtask crash` (M3.8) and `softshell check` (M4.6).

## Release secrets and settings

The `crates` job needs one secret, which only the maintainer creates and stores:

| Secret | Environment | What it is |
| :- | :- | :- |
| `CARGO_REGISTRY_TOKEN` | `crates-io` | A crates.io API token with the scopes `publish-new` and `publish-update` |

1. **The token:** crates.io → Account Settings → API Tokens, with `publish-new` and
   `publish-update`, the crates limited to `softshell-*` and `softshelldb`, and an expiry date.
   Store it as `CARGO_REGISTRY_TOKEN` in the `crates-io` environment, never in a file. crates.io
   publishes only from an account with a verified email address.
2. **The environment** (Settings → Environments): make `crates-io`. Under "Deployment branches
   and tags", allow only tags that match `v*`. A required reviewer makes each release wait for
   the maintainer's approval before anything is published.
3. **Who may tag** (Settings → Rules → Rulesets): a tag ruleset for `v*` that lets only the
   maintainer create tags, and blocks updating and deleting them. The gate checks a tag's version
   and `main`, but it is a step of the tagged commit's own workflow: anyone who can push a `v*`
   tag can reach the environment's secret.
4. Once every crate exists on crates.io, crates.io's trusted publishing, which trades the
   workflow's GitHub identity for a short-lived token, can replace the stored token. It can't
   create a crate, so the first release needs a token with `publish-new`.

## Security releases

- A fix for a vulnerability reported as `SECURITY.md` describes lands on `main` and ships as a
  patch release as soon as CI passes.
- There are no maintenance branches before 1.0.

## Changelog

[`CHANGELOG.md`](../CHANGELOG.md), at the root of the repository, lists for each release what was
added, changed, fixed, and fixed for security, and every format change with its new version
number.

## Crash reporting

softshellDB sends nothing anywhere. A panic in the engine is a bug: the application decides how
to report it, and users report it as an issue, or privately when it may be a vulnerability
(`SECURITY.md`).
