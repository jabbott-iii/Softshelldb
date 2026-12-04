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

//! `cargo xtask deps`: nothing from outside the workspace is a dependency
//! unless the user approved it (ADR-0002, first-party dependencies only;
//! `docs/02-dependency-policy.md`).
//!
//! The approvals are [`ALLOWLIST`]'s lines, `name version ADR-NNNN`, each
//! citing an ADR that `docs/decisions.md` records as `Accepted` (a
//! consistency check: the review of the change is what keeps an approval
//! honest). The list starts empty. The check reports:
//!
//! - in the members' manifests (`cargo metadata --no-deps`), every declared
//!   dependency, of every kind and platform, that is not a path dependency
//!   on a member, or an approved crate from crates.io required at exactly an
//!   approved version (`= x.y.z`);
//! - in `Cargo.lock`, read as it is written, every package that is not a
//!   member or an approved name and version from crates.io: a registry or
//!   Git package, or a path package outside the workspace (vendored code, a
//!   `[patch]` to a local copy). A package already reported in a manifest is
//!   not reported again. The lock file lists every package of every feature
//!   and platform, and reading it needs neither the network nor a cache;
//! - a Cargo manifest that is not the root's or a member's (a separate
//!   workspace, or a package the root excludes), whose dependencies nothing
//!   else checks, and any `Cargo.lock` but the root's;
//! - Git submodules, which hold code from elsewhere;
//! - `[patch]` and `[replace]` in the root `Cargo.toml`, however they are
//!   spelled (headers, dotted keys, inline tables), since they change where
//!   a crate's code comes from without changing its name;
//! - anything in `.cargo/config.toml` but the `xtask` alias, and a
//!   `.cargo/config` file, the old name cargo still reads.
//!
//! The [`DATA_DIRS`](crate::workspace::DATA_DIRS) are skipped: their
//! manifests are fixtures, which no build reads.

use std::collections::BTreeSet;

use crate::check::Finding;
use crate::error::XtaskError;
use crate::metadata::{Dependency, Metadata};
use crate::toml_keys::{self, Key};
use crate::workspace::{self, Files, Workspace};

/// The approved third-party packages, one `name version ADR-NNNN` per line.
pub(crate) const ALLOWLIST: &str = "xtask/deps-allowlist.txt";

/// The decisions file, where an approval's ADR must be `Accepted`.
const DECISIONS: &str = "docs/decisions.md";

/// The lock file.
const LOCK: &str = "Cargo.lock";

/// The cargo configuration file, and the one alias it may hold.
const CONFIG: &str = ".cargo/config.toml";
const XTASK_ALIAS: &str = "run --profile xtask --package xtask --";

/// The old name of the configuration file, which cargo still reads.
const LEGACY_CONFIG: &str = ".cargo/config";

/// crates.io, as cargo writes its source, git index and sparse index.
const CRATES_IO: [&str; 2] = [
    "registry+https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

/// One approved package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The package name.
    pub(crate) name: String,
    /// Its exact version.
    pub(crate) version: String,
    /// The line of the allowlist, from 1.
    pub(crate) line: usize,
}

/// One package of `Cargo.lock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Locked {
    /// Its name.
    pub(crate) name: String,
    /// Its version.
    pub(crate) version: String,
    /// Where it comes from; `None` for a path package.
    pub(crate) source: Option<String>,
    /// The line of its `[[package]]` header, from 1.
    pub(crate) line: usize,
}

/// Runs the check over the workspace.
///
/// # Errors
///
/// [`XtaskError`] if the allowlist, the decisions, `Cargo.lock` or the
/// files cannot be read, or the manifests cannot be listed.
pub(crate) fn run(workspace: &Workspace) -> Result<Vec<Finding>, XtaskError> {
    let allowlist = workspace.read_text(ALLOWLIST)?;
    // The decisions are needed only to check an approval.
    let decisions = if has_entries(&allowlist) {
        workspace.read_text(DECISIONS)?
    } else {
        String::new()
    };
    let (entries, mut findings) = parse_allowlist(&allowlist, &decisions);
    let manifests = Metadata::load(workspace)?;
    let in_manifests = check_manifests(&manifests, &entries);
    let reported: Vec<String> = in_manifests.iter().map(|(name, _)| name.clone()).collect();
    findings.extend(in_manifests.into_iter().map(|(_, finding)| finding));
    match parse_lock(&workspace.read_text(LOCK)?) {
        Ok(lock) => findings.extend(check_lock(&lock, &manifests, &entries, &reported)),
        Err(finding) => findings.push(finding),
    }
    findings.extend(check_files(&workspace.files()?, &manifests));
    if let Some(text) = workspace.read_text_if_present("Cargo.toml")? {
        findings.extend(check_redirects("Cargo.toml", &text));
    }
    if let Some(text) = workspace.read_text_if_present(CONFIG)? {
        findings.extend(check_config(&text));
    }
    if workspace.path(LEGACY_CONFIG).exists() {
        findings.push(Finding::new(
            LEGACY_CONFIG,
            format!(
                "cargo reads this file as well as {CONFIG}; remove it, so that {CONFIG} alone configures cargo (docs/02-dependency-policy.md)"
            ),
        ));
    }
    Ok(findings)
}

/// Findings for files that bring in code nothing else checks: submodules,
/// manifests that are not the root's or a member's, and other lock files.
pub(crate) fn check_files(files: &Files, metadata: &Metadata) -> Vec<Finding> {
    let mut findings = Vec::new();
    for gitlink in &files.gitlinks {
        findings.push(Finding::new(
            gitlink,
            "is a Git submodule: code from elsewhere, which is not allowed (docs/02-dependency-policy.md)",
        ));
    }
    let manifests: Vec<String> = metadata
        .members()
        .filter_map(|p| metadata.relative(&p.manifest))
        .collect();
    for path in &files.files {
        if workspace::is_data(path) {
            continue;
        }
        let name = path.rsplit('/').next().unwrap_or(path);
        let message = match name {
            ".gitmodules" => {
                "declares Git submodules: code from elsewhere, which is not allowed (docs/02-dependency-policy.md)"
            }
            "Cargo.toml" if path != "Cargo.toml" && !manifests.contains(path) => {
                "is a Cargo manifest outside the workspace's members, whose dependencies no check reads; make it a member or remove it (docs/02-dependency-policy.md)"
            }
            "Cargo.lock" if path != LOCK => {
                "is a lock file outside the workspace's own, whose packages no check reads (docs/02-dependency-policy.md)"
            }
            _ => continue,
        };
        findings.push(Finding::new(path, message));
    }
    findings
}

/// Whether the allowlist `text` has a line that is not blank or a comment.
fn has_entries(text: &str) -> bool {
    text.lines()
        .any(|line| !line.split('#').next().unwrap_or("").trim().is_empty())
}

/// The valid entries of the allowlist `text`, and a finding for each line
/// that is not one. `decisions` is the text of `docs/decisions.md`.
pub(crate) fn parse_allowlist(text: &str, decisions: &str) -> (Vec<Entry>, Vec<Finding>) {
    let accepted = accepted_adrs(decisions);
    let mut entries: Vec<Entry> = Vec::new();
    let mut findings = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = index + 1;
        let content = raw.split('#').next().unwrap_or("").trim();
        if content.is_empty() {
            continue;
        }
        let problem = |message: String| Finding::at_line(ALLOWLIST, line, message);
        let fields: Vec<&str> = content.split_whitespace().collect();
        let [name, version, adr] = fields[..] else {
            findings.push(problem("expected `name version ADR-NNNN`".to_owned()));
            continue;
        };
        if !is_package_name(name) {
            findings.push(problem(format!("`{name}` is not a package name")));
        } else if !is_exact_version(version) {
            findings.push(problem(format!(
                "`{version}` is not an exact version such as `1.2.3`"
            )));
        } else if !is_adr(adr) {
            findings.push(problem(format!(
                "`{adr}` is not an ADR number such as `ADR-0023`"
            )));
        } else if !accepted.contains(adr) {
            findings.push(problem(format!(
                "{adr} is not `Accepted` in {DECISIONS}; only the user approves a dependency"
            )));
        } else if entries
            .iter()
            .any(|e| e.name == name && e.version == version)
        {
            findings.push(problem(format!("`{name} {version}` is listed twice")));
        } else {
            entries.push(Entry {
                name: name.to_owned(),
                version: version.to_owned(),
                line,
            });
        }
    }
    (entries, findings)
}

/// The ADRs `docs/decisions.md` records as `Accepted`.
fn accepted_adrs(decisions: &str) -> BTreeSet<String> {
    let mut accepted = BTreeSet::new();
    let mut current: Option<&str> = None;
    for line in decisions.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            current = rest.split_whitespace().next().filter(|id| is_adr(id));
        } else if let Some(status) = line.strip_prefix("- **Status:** ")
            && let Some(id) = current.take()
            && status.starts_with("Accepted")
        {
            accepted.insert(id.to_owned());
        }
    }
    accepted
}

fn is_adr(text: &str) -> bool {
    text.strip_prefix("ADR-")
        .is_some_and(|n| n.len() == 4 && n.bytes().all(|b| b.is_ascii_digit()))
}

fn is_package_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `MAJOR.MINOR.PATCH`, with an optional `-pre-release` and `+build`.
fn is_exact_version(text: &str) -> bool {
    let (core, rest) = match text.find(['-', '+']) {
        Some(at) => text.split_at(at),
        None => (text, ""),
    };
    let numbers: Vec<&str> = core.split('.').collect();
    let numeric = |n: &&str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    numbers.len() == 3
        && numbers.iter().all(numeric)
        && rest.get(1..).is_none_or(|r| {
            !r.is_empty()
                && r.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        })
}

/// The manifest pass: for every member's declared dependency that is not
/// allowed, the dependency's name and the finding.
pub(crate) fn check_manifests(metadata: &Metadata, entries: &[Entry]) -> Vec<(String, Finding)> {
    let mut findings = Vec::new();
    for package in metadata.members() {
        let manifest = metadata.display(&package.manifest);
        for dependency in &package.dependencies {
            if let Some(message) = manifest_problem(metadata, dependency, entries) {
                findings.push((
                    dependency.name.clone(),
                    Finding::new(&manifest, format!("{}: {message}", dependency.table())),
                ));
            }
        }
    }
    findings
}

fn manifest_problem(
    metadata: &Metadata,
    dependency: &Dependency,
    entries: &[Entry],
) -> Option<String> {
    let name = &dependency.name;
    if let Some(dir) = &dependency.path
        && metadata.member_at(dir).is_some()
    {
        return None;
    }
    let from = match (&dependency.path, &dependency.source, &dependency.registry) {
        (Some(dir), _, _) => format!(
            "is a path dependency outside the workspace ({})",
            metadata.display(dir)
        ),
        // crates.io, however the manifest names it (`registry = "crates-io"`
        // fills in `registry` too).
        (None, Some(source), _) if CRATES_IO.contains(&source.as_str()) => {
            let approved: Vec<&str> = entries
                .iter()
                .filter(|e| e.name == *name)
                .map(|e| e.version.as_str())
                .collect();
            if approved.is_empty() {
                "comes from crates.io".to_owned()
            } else if dependency.req.strip_prefix('=').is_some_and(|v| {
                // Cargo drops build metadata from a requirement.
                approved
                    .iter()
                    .any(|a| a.split('+').next() == Some(v.trim()))
            }) {
                return None;
            } else {
                return Some(format!(
                    "`{name}` is approved only at an exact version: write `= {}`, not `{}`",
                    approved.join("` or `= "),
                    dependency.req
                ));
            }
        }
        (None, Some(source), _) if source.starts_with("git+") => {
            format!("comes from git ({source})")
        }
        (None, _, Some(registry)) => format!("comes from the registry `{registry}`"),
        (None, Some(source), None) => format!("comes from {source}"),
        (None, None, None) => "is not a workspace crate".to_owned(),
    };
    Some(format!(
        "`{name}` {from} and is not an approved crate from crates.io in {ALLOWLIST}; a third-party crate needs the user's approval (docs/02-dependency-policy.md)"
    ))
}

/// The packages of the lock file `text`: its `[[package]]` tables, each
/// with a `name` and a `version`.
///
/// # Errors
///
/// A [`Finding`] if the file cannot be read as TOML or a package lacks its
/// name or version.
pub(crate) fn parse_lock(text: &str) -> Result<Vec<Locked>, Finding> {
    let keys = toml_keys::keys(text).map_err(|err| {
        Finding::at_line(
            LOCK,
            err.line,
            format!("cannot read this TOML: a {} never ends", err.what),
        )
    })?;
    let mut packages: Vec<(usize, Vec<&Key>)> = Vec::new();
    for key in &keys {
        match key.path.as_slice() {
            [package] if package == "package" => packages.push((key.line, Vec::new())),
            [package, ..] if package == "package" => {
                if let Some((_, fields)) = packages.last_mut() {
                    fields.push(key);
                }
            }
            _ => {}
        }
    }
    packages
        .into_iter()
        .map(|(line, fields)| {
            let field = |name: &str| {
                fields
                    .iter()
                    .find(|k| k.path.len() == 2 && k.path.get(1).is_some_and(|p| p == name))
                    .and_then(|k| toml_keys::string_value(&k.value))
            };
            match (field("name"), field("version")) {
                (Some(name), Some(version)) => Ok(Locked {
                    name,
                    version,
                    source: field("source"),
                    line,
                }),
                _ => Err(Finding::at_line(
                    LOCK,
                    line,
                    "a `[[package]]` needs a `name` and a `version`, each a string",
                )),
            }
        })
        .collect()
}

/// The lock file pass: findings for every package in `lock` that is not a
/// member of `metadata` or an approved crate from crates.io, except those
/// named in `reported` (already reported in a manifest).
pub(crate) fn check_lock(
    lock: &[Locked],
    metadata: &Metadata,
    entries: &[Entry],
    reported: &[String],
) -> Vec<Finding> {
    let mut findings = Vec::new();
    for package in lock {
        if reported.contains(&package.name) {
            continue;
        }
        let Locked {
            name,
            version,
            source,
            line,
        } = package;
        let message = match source {
            None if metadata
                .members()
                .any(|m| m.name == *name && m.version == *version) =>
            {
                continue;
            }
            None => format!(
                "`{name} {version}` is a path package outside the workspace's members; vendored or copied code is a dependency too (docs/02-dependency-policy.md)"
            ),
            Some(source)
                if CRATES_IO.contains(&source.as_str())
                    && entries
                        .iter()
                        .any(|e| e.name == *name && e.version == *version) =>
            {
                continue;
            }
            Some(source) => format!(
                "`{name} {version}` from {source} is not an approved crate from crates.io in {ALLOWLIST}; a third-party crate needs the user's approval (docs/02-dependency-policy.md)"
            ),
        };
        findings.push(Finding::at_line(LOCK, *line, message));
    }
    findings
}

/// Findings for `[patch]` and `[replace]` in the root manifest `text`
/// (the file at `path`), which redirect where a crate's code comes from.
fn check_redirects(path: &str, text: &str) -> Vec<Finding> {
    let keys = match toml_keys::keys(text) {
        Ok(keys) => keys,
        Err(err) => return vec![unreadable(path, &err)],
    };
    let mut findings = Vec::new();
    let mut seen = Vec::new();
    for key in keys {
        let Some(table) = key
            .path
            .first()
            .filter(|t| matches!(t.as_str(), "patch" | "replace"))
        else {
            continue;
        };
        if seen.contains(&key.line) {
            continue;
        }
        seen.push(key.line);
        findings.push(Finding::at_line(
            path,
            key.line,
            format!(
                "`{table}` changes where cargo gets a crate's code, which is not allowed (docs/02-dependency-policy.md)"
            ),
        ));
    }
    findings
}

/// Findings for every key of `.cargo/config.toml` (`text`) but the `xtask`
/// alias, which must be exactly [`XTASK_ALIAS`].
fn check_config(text: &str) -> Vec<Finding> {
    let keys = match toml_keys::keys(text) {
        Ok(keys) => keys,
        Err(err) => return vec![unreadable(CONFIG, &err)],
    };
    let mut findings = Vec::new();
    let mut seen = Vec::new();
    for key in keys {
        let message = match key.path.as_slice() {
            [alias] if alias == "alias" => continue,
            [alias, xtask] if alias == "alias" && xtask == "xtask" => {
                if toml_keys::string_value(&key.value).as_deref() == Some(XTASK_ALIAS) {
                    continue;
                }
                format!("the `xtask` alias must be `\"{XTASK_ALIAS}\"`")
            }
            path => format!(
                "`{}` is not allowed: {CONFIG} holds only the `xtask` alias, so that it cannot change where cargo gets code or how it builds (docs/02-dependency-policy.md)",
                path.join(".")
            ),
        };
        if seen.contains(&key.line) {
            continue;
        }
        seen.push(key.line);
        findings.push(Finding::at_line(CONFIG, key.line, message));
    }
    findings
}

fn unreadable(path: &str, err: &toml_keys::TomlError) -> Finding {
    Finding::at_line(
        path,
        err.line,
        format!("cannot read this TOML: a {} never ends", err.what),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::tests::{dependency, dependency_with, metadata, package};

    const CRATES_IO: &str = "registry+https://github.com/rust-lang/crates.io-index";
    const SPARSE: &str = "sparse+https://index.crates.io/";

    const DECISIONS_TEXT: &str = "\
```markdown
## ADR-NNNN — <title>

- **Status:** Proposed | Accepted | Superseded by ADR-NNNN
```

## ADR-0001 — One engine

- **Status:** Accepted (user decision, 2026-11-01)

## ADR-0030 — Use some crate

- **Status:** Proposed

## ADR-0031 — Use another crate

- **Status:** Accepted (user decision, 2026-12-01)
";

    fn entries(text: &str) -> Vec<Entry> {
        let (entries, findings) = parse_allowlist(text, DECISIONS_TEXT);
        assert_eq!(findings, []);
        entries
    }

    fn strings(findings: &[Finding]) -> Vec<String> {
        findings.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn the_shipped_allowlist_is_valid_and_empty() {
        let text = include_str!("../deps-allowlist.txt");
        let decisions = include_str!("../../docs/decisions.md");
        assert!(!has_entries(text));
        assert_eq!(parse_allowlist(text, decisions), (vec![], vec![]));
        let crlf = text.replace('\n', "\r\n");
        assert_eq!(parse_allowlist(&crlf, decisions), (vec![], vec![]));
    }

    #[test]
    fn an_allowlist_with_only_comments_has_no_entries() {
        assert!(!has_entries("# a comment\n\n   # another\n"));
        assert!(has_entries("# a comment\nfoo 1.0.0 ADR-0031\n"));
        assert!(has_entries("foo 1.0.0 ADR-0031 # trailing\n"));
    }

    #[test]
    fn accepted_adrs_are_read_from_the_real_decisions() {
        let decisions = include_str!("../../docs/decisions.md");
        for text in [decisions.to_owned(), decisions.replace('\n', "\r\n")] {
            let accepted = accepted_adrs(&text);
            assert!(accepted.contains("ADR-0002"));
            assert!(accepted.contains("ADR-0021"));
            // The template, in a code fence, is no ADR.
            assert!(accepted.iter().all(|id| is_adr(id)));
        }
        let accepted = accepted_adrs(DECISIONS_TEXT);
        assert_eq!(
            accepted.into_iter().collect::<Vec<_>>(),
            ["ADR-0001", "ADR-0031"]
        );
    }

    #[test]
    fn allowlist_lines() {
        let text = "\
# A comment.

foo 1.2.3 ADR-0031  # approved in December
bar 0.4.0-rc.1+build.5 ADR-0031
foo 1.2.3 ADR-0031
baz 1.2 ADR-0031
qux 1.2.3 ADR-0030
quux 1.2.3 ADR-0099
no-adr 1.0.0
bad/name 1.0.0 ADR-0031
x 1.0.0 adr-31
";
        let (entries, findings) = parse_allowlist(text, DECISIONS_TEXT);
        let names: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.line)).collect();
        assert_eq!(names, [("foo", 3), ("bar", 4)]);
        assert_eq!(
            strings(&findings),
            [
                "xtask/deps-allowlist.txt:5: `foo 1.2.3` is listed twice",
                "xtask/deps-allowlist.txt:6: `1.2` is not an exact version such as `1.2.3`",
                "xtask/deps-allowlist.txt:7: ADR-0030 is not `Accepted` in docs/decisions.md; only the user approves a dependency",
                "xtask/deps-allowlist.txt:8: ADR-0099 is not `Accepted` in docs/decisions.md; only the user approves a dependency",
                "xtask/deps-allowlist.txt:9: expected `name version ADR-NNNN`",
                "xtask/deps-allowlist.txt:10: `bad/name` is not a package name",
                "xtask/deps-allowlist.txt:11: `adr-31` is not an ADR number such as `ADR-0023`",
            ]
        );
    }

    #[test]
    fn manifests_may_declare_only_members_and_pinned_approvals_from_crates_io() {
        let m = metadata(
            &[
                package(
                    "softshell-txn",
                    "crates/txn",
                    None,
                    &[
                        dependency("softshell-core", None, Some("crates/core"), None, "^0.1.0"),
                        dependency("serde", None, None, Some(CRATES_IO), "^1"),
                        dependency("tokio", Some("dev"), None, Some(CRATES_IO), "^1"),
                        dependency("cc", Some("build"), None, Some(CRATES_IO), "^1"),
                        dependency("local", None, Some("vendor/local"), None, "*"),
                        dependency("gitdep", None, None, Some("git+https://example.com/x"), "*"),
                        dependency("foo", None, None, Some(CRATES_IO), "=1.2.3"),
                        dependency("foo", Some("dev"), None, Some(SPARSE), "= 1.2.3"),
                        dependency("bar", None, None, Some(CRATES_IO), "^0.4.0"),
                        dependency(
                            "foo",
                            None,
                            None,
                            Some("git+https://example.com/fork"),
                            "=1.2.3",
                        ),
                        dependency_with(
                            "foo",
                            None,
                            None,
                            Some("registry+https://example.com/index"),
                            "=1.2.3",
                            &[],
                            "\"https://example.com/index\"",
                        ),
                    ],
                ),
                package("softshell-core", "crates/core", None, &[]),
            ],
            &["softshell-txn-id", "softshell-core-id"],
        );
        let approved = entries("foo 1.2.3 ADR-0031\nbar 0.4.0 ADR-0031\n");
        let found = check_manifests(&m, &approved);
        let names: Vec<_> = found.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "serde", "tokio", "cc", "local", "gitdep", "bar", "foo", "foo"
            ]
        );
        let messages: Vec<_> = found.iter().map(|(_, f)| f.to_string()).collect();
        let tail = "and is not an approved crate from crates.io in xtask/deps-allowlist.txt; a third-party crate needs the user's approval (docs/02-dependency-policy.md)";
        assert_eq!(
            messages,
            [
                format!("crates/txn/Cargo.toml: [dependencies]: `serde` comes from crates.io {tail}"),
                format!("crates/txn/Cargo.toml: [dev-dependencies]: `tokio` comes from crates.io {tail}"),
                format!("crates/txn/Cargo.toml: [build-dependencies]: `cc` comes from crates.io {tail}"),
                format!("crates/txn/Cargo.toml: [dependencies]: `local` is a path dependency outside the workspace (vendor/local) {tail}"),
                format!("crates/txn/Cargo.toml: [dependencies]: `gitdep` comes from git (git+https://example.com/x) {tail}"),
                "crates/txn/Cargo.toml: [dependencies]: `bar` is approved only at an exact version: write `= 0.4.0`, not `^0.4.0`".to_owned(),
                format!("crates/txn/Cargo.toml: [dependencies]: `foo` comes from git (git+https://example.com/fork) {tail}"),
                format!("crates/txn/Cargo.toml: [dependencies]: `foo` comes from the registry `https://example.com/index` {tail}"),
            ]
        );
    }

    #[test]
    fn a_platform_dependency_names_its_platform() {
        let mut dep = dependency("winapi", None, None, Some(CRATES_IO), "^0.3");
        dep = dep.replace(r#""target": null"#, r#""target": "cfg(windows)""#);
        let m = metadata(
            &[package(
                "softshell-platform",
                "crates/platform",
                None,
                &[dep],
            )],
            &["softshell-platform-id"],
        );
        let found = check_manifests(&m, &[]);
        assert!(
            found[0]
                .1
                .message
                .starts_with("[dependencies] for `cfg(windows)`: `winapi`")
        );
    }

    const LOCK_TEXT: &str = r#"# This file is automatically @generated by Cargo.
version = 4

[[package]]
name = "softshell-core"
version = "0.1.0"

[[package]]
name = "foo"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "abc"

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = [
 "already",
]

[[package]]
name = "already"
version = "1.0.0"
source = "sparse+https://index.crates.io/"

[[package]]
name = "vendored"
version = "0.1.0"

[[package]]
name = "softshell-core"
version = "0.2.0"

[[package]]
name = "foo"
version = "1.2.4"
source = "git+https://example.com/fork#abc"
"#;

    #[test]
    fn reads_the_lock_file_as_written() {
        let lock = parse_lock(LOCK_TEXT).unwrap();
        let summary: Vec<_> = lock
            .iter()
            .map(|p| {
                (
                    p.name.as_str(),
                    p.version.as_str(),
                    p.source.as_deref(),
                    p.line,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("softshell-core", "0.1.0", None, 4),
                ("foo", "1.2.3", Some(CRATES_IO), 8),
                ("serde", "1.0.0", Some(CRATES_IO), 14),
                ("already", "1.0.0", Some(SPARSE), 22),
                ("vendored", "0.1.0", None, 27),
                ("softshell-core", "0.2.0", None, 31),
                ("foo", "1.2.4", Some("git+https://example.com/fork#abc"), 35),
            ]
        );
        assert_eq!(parse_lock(&LOCK_TEXT.replace('\n', "\r\n")).unwrap(), lock);
        let real = parse_lock(include_str!("../../Cargo.lock")).unwrap();
        assert!(real.iter().all(|p| p.source.is_none()), "{real:?}");
        assert_eq!(real.len(), 13);
    }

    #[test]
    fn unreadable_lock_files_are_found() {
        assert_eq!(
            parse_lock("[[package]]\nname = \"a\"\n")
                .unwrap_err()
                .to_string(),
            "Cargo.lock:1: a `[[package]]` needs a `name` and a `version`, each a string"
        );
        assert_eq!(
            parse_lock("[[package]]\nname = \"a\"\nversion = 1\n")
                .unwrap_err()
                .to_string(),
            "Cargo.lock:1: a `[[package]]` needs a `name` and a `version`, each a string"
        );
        assert_eq!(
            parse_lock("[[package]]\nname = \"a\n")
                .unwrap_err()
                .to_string(),
            "Cargo.lock:2: cannot read this TOML: a string never ends"
        );
        assert_eq!(parse_lock("version = 4\n"), Ok(vec![]));
    }

    #[test]
    fn the_lock_file_may_hold_only_members_and_approvals_from_crates_io() {
        let m = metadata(
            &[package("softshell-core", "crates/core", None, &[])],
            &["softshell-core-id"],
        );
        let lock = parse_lock(LOCK_TEXT).unwrap();
        let approved = entries("foo 1.2.3 ADR-0031\nfoo 1.2.4 ADR-0031\nstale 2.0.0 ADR-0031\n");
        let found = check_lock(&lock, &m, &approved, &["already".to_owned()]);
        assert_eq!(
            strings(&found),
            [
                "Cargo.lock:14: `serde 1.0.0` from registry+https://github.com/rust-lang/crates.io-index is not an approved crate from crates.io in xtask/deps-allowlist.txt; a third-party crate needs the user's approval (docs/02-dependency-policy.md)",
                "Cargo.lock:27: `vendored 0.1.0` is a path package outside the workspace's members; vendored or copied code is a dependency too (docs/02-dependency-policy.md)",
                "Cargo.lock:31: `softshell-core 0.2.0` is a path package outside the workspace's members; vendored or copied code is a dependency too (docs/02-dependency-policy.md)",
                "Cargo.lock:35: `foo 1.2.4` from git+https://example.com/fork#abc is not an approved crate from crates.io in xtask/deps-allowlist.txt; a third-party crate needs the user's approval (docs/02-dependency-policy.md)",
            ]
        );
    }

    #[test]
    fn redirecting_tables_are_found() {
        let text = "[workspace]\n[patch.crates-io]\nserde = { git = \"x\" }\n[replace]\n  [patch.'https://github.com/x']\n[profile.xtask]\n[workspace.dependencies]\n";
        for text in [text.to_owned(), text.replace('\n', "\r\n")] {
            let lines: Vec<_> = check_redirects("Cargo.toml", &text)
                .iter()
                .map(|f| f.location.clone())
                .collect();
            assert_eq!(
                lines,
                [
                    "Cargo.toml:2",
                    "Cargo.toml:3",
                    "Cargo.toml:4",
                    "Cargo.toml:5"
                ]
            );
        }
        assert_eq!(
            strings(&check_redirects("Cargo.toml", "patch = { x = 1 }\n")),
            [
                "Cargo.toml:1: `patch` changes where cargo gets a crate's code, which is not allowed (docs/02-dependency-policy.md)"
            ]
        );
        // The real manifest redirects nothing.
        assert_eq!(
            check_redirects("Cargo.toml", include_str!("../../Cargo.toml")),
            []
        );
    }

    #[test]
    fn the_config_holds_only_the_xtask_alias() {
        assert_eq!(check_config(include_str!("../../.cargo/config.toml")), []);
        assert_eq!(
            check_config("alias = { xtask = \"run --profile xtask --package xtask --\" }\n"),
            []
        );
        assert_eq!(
            check_config("alias.xtask = 'run --profile xtask --package xtask --'\n"),
            []
        );
        let config = "\
[alias]
xtask = \"run --package xtask\"
b = \"build\"
[source.crates-io]
replace-with = \"v\"
\"source\" . 'v' . directory = \"vendor\"
[build]
rustflags = [\"--cfg\", \"x\"]
[net]
offline = false
paths = [\"../fork\"]
";
        let other = |key: &str| {
            format!(
                "`{key}` is not allowed: .cargo/config.toml holds only the `xtask` alias, so that it cannot change where cargo gets code or how it builds (docs/02-dependency-policy.md)"
            )
        };
        let lines: Vec<_> = check_config(config)
            .iter()
            .map(|f| (f.location.clone(), f.message.clone()))
            .collect();
        assert_eq!(
            lines,
            [
                (
                    ".cargo/config.toml:2".to_owned(),
                    "the `xtask` alias must be `\"run --profile xtask --package xtask --\"`"
                        .to_owned()
                ),
                (".cargo/config.toml:3".to_owned(), other("alias.b")),
                (".cargo/config.toml:4".to_owned(), other("source.crates-io")),
                (
                    ".cargo/config.toml:5".to_owned(),
                    other("source.crates-io.replace-with")
                ),
                (
                    ".cargo/config.toml:6".to_owned(),
                    other("source.crates-io.source.v.directory")
                ),
                (".cargo/config.toml:7".to_owned(), other("build")),
                (".cargo/config.toml:8".to_owned(), other("build.rustflags")),
                (".cargo/config.toml:9".to_owned(), other("net")),
                (".cargo/config.toml:10".to_owned(), other("net.offline")),
                (".cargo/config.toml:11".to_owned(), other("net.paths")),
            ]
        );
        assert_eq!(
            strings(&check_config("[alias\n")),
            [".cargo/config.toml:1: cannot read this TOML: a key never ends"]
        );
    }

    #[test]
    fn files_that_bring_in_unchecked_code() {
        let m = metadata(
            &[package("softshell-core", "crates/core", None, &[])],
            &["softshell-core-id"],
        );
        let files = Files {
            files: [
                "Cargo.toml",
                "Cargo.lock",
                "crates/core/Cargo.toml",
                "tools/helper/Cargo.toml",
                "tools/helper/Cargo.lock",
                ".gitmodules",
                "tests/fixtures/x/v1/Cargo.toml",
                "xtask/tests/fixtures/deps-registry/Cargo.toml",
                "xtask/tests/fixtures/deps-registry/Cargo.lock",
                "docs/Cargo.toml.md",
            ]
            .map(str::to_owned)
            .to_vec(),
            gitlinks: vec!["vendor/sub".to_owned()],
            links: vec![],
        };
        let locations: Vec<_> = check_files(&files, &m)
            .into_iter()
            .map(|f| f.location)
            .collect();
        assert_eq!(
            locations,
            [
                "vendor/sub",
                "tools/helper/Cargo.toml",
                "tools/helper/Cargo.lock",
                ".gitmodules"
            ]
        );
    }

    #[test]
    fn crates_io_named_as_a_registry_is_crates_io() {
        let m = metadata(
            &[package(
                "softshell-platform",
                "crates/platform",
                None,
                &[
                    dependency_with(
                        "foo",
                        None,
                        None,
                        Some(CRATES_IO),
                        "=1.0.0",
                        &[],
                        "\"https://github.com/rust-lang/crates.io-index\"",
                    ),
                    dependency_with(
                        "bar",
                        None,
                        None,
                        Some(SPARSE),
                        "=1.0.0",
                        &[],
                        "\"sparse+https://index.crates.io/\"",
                    ),
                ],
            )],
            &["softshell-platform-id"],
        );
        let approved = entries("foo 1.0.0 ADR-0031\nbar 1.0.0 ADR-0031\n");
        assert_eq!(check_manifests(&m, &approved), []);
    }

    #[test]
    fn approved_versions_with_build_metadata() {
        let m = metadata(
            &[package(
                "softshell-platform",
                "crates/platform",
                None,
                &[dependency("wasi", None, None, Some(CRATES_IO), "=0.11.0")],
            )],
            &["softshell-platform-id"],
        );
        let approved = entries("wasi 0.11.0+wasi-snapshot-preview1 ADR-0031\n");
        assert_eq!(check_manifests(&m, &approved), []);
    }

    #[test]
    fn exact_versions() {
        for good in [
            "0.0.0",
            "1.2.3",
            "10.20.30",
            "1.0.0-alpha.1",
            "1.0.0+build",
            "1.0.0-rc.1+b.2",
        ] {
            assert!(is_exact_version(good), "{good}");
        }
        for bad in [
            "", "1", "1.2", "1.2.3.4", "^1.2.3", "=1.2.3", "1.x.3", "1.2.3-", "1..3", "v1.2.3",
        ] {
            assert!(!is_exact_version(bad), "{bad}");
        }
    }
}
