# 05 — Versioning and release

This document says what a release contains, how versions are numbered, how on-disk formats stay
compatible, and how a release is made. No release exists yet; M8.5 builds the release pipeline,
and the maintainer makes every release by hand.

## What gets released

| Artifact | Where | Built by |
| :- | :- | :- |
| The library crates: `softshelldb` and the `softshell-*` crates it depends on | crates.io | The release workflow (M8.5) |
| The `softshell` binary | GitHub Releases: `.tar.gz` for Linux and macOS, `.zip` for Windows, with a `SHA256SUMS` file computed by the runner's `sha256sum` | The release workflow, one job per target |

`xtask`, `softshell-bench`, and `softshell-fuzz` set `publish = false`.

## Build profiles

| Profile | Used for | Settings |
| :- | :- | :- |
| `dev` | Everyday builds and tests | Cargo's defaults |
| `release` | Published crates and the `softshell` binary | Cargo's defaults plus `lto = "thin"` and `codegen-units = 1`, which M4.5 measures before keeping |
| `xtask` | The `xtask` binary | Inherits `dev` with `opt-level = 3`, so checks over the whole workspace run fast |

No profile turns on the `dev` or `fault-injection` features, and overflow checks stay on in `dev`.

## Crate names

- The facade publishes as `softshelldb`. The lower crates publish as `softshell-core`,
  `softshell-platform`, and so on.
- M8.5 confirms that every name is free on crates.io before the first release, and the maintainer
  reserves them.

## Version numbers

- Every published crate shares one version, set in `[workspace.package]`.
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
2. The maintainer updates the version in `[workspace.package]` and `CHANGELOG.md` in an ordinary
   pull request.
3. The maintainer tags the merge commit `v<version>` and pushes the tag.
4. The release workflow, which M8.5 adds and which runs only on tags:
   - checks that the tag is on `main` and matches `[workspace.package]`;
   - runs `cargo xtask ci` again;
   - builds the `softshell` binary for each target and writes `SHA256SUMS`;
   - publishes the crates to crates.io in dependency order, with a token from the repository's
     secret storage;
   - creates the GitHub release with the binaries and the release notes.
5. Nothing in `xtask` uploads, publishes, or reads a secret.

## Security releases

- A fix for a vulnerability reported as `SECURITY.md` describes lands on `main` and ships as a
  patch release as soon as CI passes.
- There are no maintenance branches before 1.0.

## Changelog

`CHANGELOG.md`, which M8.5 creates, lists for each release what was added, changed, fixed, and
fixed for security, and every format change with its new version number.

## Crash reporting

softshellDB sends nothing anywhere. A panic in the engine is a bug: the application decides how
to report it, and users report it as an issue, or privately when it may be a vulnerability
(`SECURITY.md`).
