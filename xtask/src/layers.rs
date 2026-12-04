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

//! `cargo xtask layers`: each crate depends only on the workspace crates
//! its row of the dependency matrix allows (ADR-0005, layered crates),
//! counting normal, dev, and build dependencies on every platform.
//!
//! The matrix is the first table under `## Dependency matrix` in
//! [`ARCHITECTURE`], read each time the check runs, so the document is its
//! only copy. Its columns are the package, its directory, and what it may
//! depend on: `—` for nothing, `any workspace crate`, or the crates'
//! directory names, such as `` `core`, `codec` ``, where a directory name
//! is the last part of a row's directory. Dependencies from outside the
//! workspace are `deps`'s business.

use crate::check::Finding;
use crate::error::XtaskError;
use crate::metadata::Metadata;
use crate::workspace::Workspace;

/// The document that holds the dependency matrix.
pub(crate) const ARCHITECTURE: &str = "docs/01-architecture.md";

/// The heading of the matrix's section.
const HEADING: &str = "## Dependency matrix";

/// The matrix's header row, cell by cell.
const COLUMNS: [&str; 3] = ["Package", "Directory", "May depend on"];

/// What a crate may depend on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Allowed {
    /// These workspace crates only, by package name.
    Only(Vec<String>),
    /// Any workspace crate.
    Any,
}

/// One row of the matrix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    /// The package name, such as `softshell-core`.
    pub(crate) package: String,
    /// Its directory, relative to the root, such as `crates/core`.
    pub(crate) dir: String,
    /// What it may depend on.
    pub(crate) allowed: Allowed,
    /// The third cell as written, for messages.
    pub(crate) written: String,
    /// Its line in the document, from 1.
    pub(crate) line: usize,
}

/// Runs the check over the workspace.
///
/// # Errors
///
/// [`XtaskError`] if the document cannot be read or cargo fails.
pub(crate) fn run(workspace: &Workspace) -> Result<Vec<Finding>, XtaskError> {
    let (rows, mut findings) = parse_matrix(&workspace.read_text(ARCHITECTURE)?);
    let metadata = Metadata::load(workspace)?;
    findings.extend(check(&metadata, &rows));
    Ok(findings)
}

/// The matrix in `doc`, the text of [`ARCHITECTURE`], and a finding for
/// each part of it that does not read as a matrix.
pub(crate) fn parse_matrix(doc: &str) -> (Vec<Row>, Vec<Finding>) {
    let lines: Vec<&str> = doc.lines().collect();
    let Some(heading) = lines.iter().position(|l| l.trim_end() == HEADING) else {
        return (
            Vec::new(),
            vec![Finding::new(
                ARCHITECTURE,
                format!("has no `{HEADING}` section, which `layers` reads"),
            )],
        );
    };
    let section = lines
        .iter()
        .enumerate()
        .skip(heading + 1)
        .take_while(|(_, l)| !l.starts_with("## "));
    let table: Vec<(usize, &str)> = section
        .skip_while(|(_, l)| !l.starts_with('|'))
        .take_while(|(_, l)| l.starts_with('|'))
        .map(|(i, l)| (i + 1, *l))
        .collect();
    let mut findings = Vec::new();
    let mut table = table.into_iter();
    let header = table.next();
    if header.map(|(_, l)| cells(l)) != Some(COLUMNS.iter().map(|c| (*c).to_owned()).collect()) {
        let line = header.map_or(heading + 1, |(n, _)| n);
        findings.push(Finding::at_line(
            ARCHITECTURE,
            line,
            format!(
                "the dependency matrix must be a table whose columns are `{}`",
                COLUMNS.join("`, `")
            ),
        ));
        return (Vec::new(), findings);
    }
    // The separator row, `| :- | :- | :- |`.
    table.next();
    // Each row as written: (line, package, directory, third cell).
    let mut written = Vec::new();
    for (line, text) in table {
        let row = cells(text);
        let parsed = match row.as_slice() {
            [package, dir, allowed] => code(package)
                .zip(code(dir))
                .map(|(p, d)| (p.to_owned(), d.to_owned(), allowed.clone())),
            _ => None,
        };
        match parsed {
            Some((package, dir, allowed)) => written.push((line, package, dir, allowed)),
            None => findings.push(Finding::at_line(
                ARCHITECTURE,
                line,
                "a row of the dependency matrix must name a package and its directory, each in backticks",
            )),
        }
    }
    let short = |dir: &str| dir.rsplit('/').next().unwrap_or(dir).to_owned();
    let mut rows = Vec::new();
    for (line, package, dir, allowed_text) in &written {
        let mut problem = |message: String| {
            findings.push(Finding::at_line(ARCHITECTURE, *line, message));
        };
        if written.iter().any(|(l, p, _, _)| p == package && l < line) {
            problem(format!("`{package}` has two rows"));
            continue;
        }
        if written
            .iter()
            .any(|(l, _, d, _)| short(d) == short(dir) && l < line)
        {
            problem(format!(
                "two rows have the directory name `{}`, which the matrix names crates by",
                short(dir)
            ));
            continue;
        }
        let allowed = match allowed_text.as_str() {
            "—" => Some(Allowed::Only(Vec::new())),
            "any workspace crate" => Some(Allowed::Any),
            list => {
                let mut names = Vec::new();
                for item in list.split(',') {
                    let target = code(item.trim()).and_then(|name| {
                        written
                            .iter()
                            .find(|(_, _, d, _)| short(d) == name)
                            .map(|(_, p, _, _)| p.clone())
                    });
                    match target {
                        Some(target) => names.push(target),
                        None => {
                            problem(format!(
                                "in the row of `{package}`, \"{}\" is not a row's directory name in backticks",
                                item.trim()
                            ));
                            names.clear();
                            break;
                        }
                    }
                }
                (!names.is_empty()).then_some(Allowed::Only(names))
            }
        };
        if let Some(allowed) = allowed {
            rows.push(Row {
                package: package.clone(),
                dir: dir.clone(),
                allowed,
                written: allowed_text.clone(),
                line: *line,
            });
        }
    }
    (rows, findings)
}

/// A Markdown table row's cells, trimmed.
fn cells(line: &str) -> Vec<String> {
    let inner = line.trim().strip_prefix('|').unwrap_or(line);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    inner.split('|').map(|c| c.trim().to_owned()).collect()
}

/// The text of `cell` if it is one code span: `` `core` `` is `core`.
fn code(cell: &str) -> Option<&str> {
    let inner = cell.strip_prefix('`')?.strip_suffix('`')?;
    (!inner.is_empty() && !inner.contains('`')).then_some(inner)
}

/// The findings for `metadata`'s members against the matrix's `rows`.
pub(crate) fn check(metadata: &Metadata, rows: &[Row]) -> Vec<Finding> {
    let mut findings = Vec::new();
    for row in rows {
        if !metadata.members().any(|p| p.name == row.package) {
            findings.push(Finding::at_line(
                ARCHITECTURE,
                row.line,
                format!(
                    "the dependency matrix has a row for `{}`, which is not a workspace member",
                    row.package
                ),
            ));
        }
    }
    for package in metadata.members() {
        let manifest = metadata.display(&package.manifest);
        let Some(row) = rows.iter().find(|row| row.package == package.name) else {
            findings.push(Finding::new(
                manifest,
                format!(
                    "`{}` has no row in the dependency matrix in {ARCHITECTURE} (ADR-0005)",
                    package.name
                ),
            ));
            continue;
        };
        let dir = metadata.display(&package.dir);
        if dir != row.dir {
            findings.push(Finding::new(
                manifest.clone(),
                format!(
                    "`{}` is in `{dir}`, but its row of the dependency matrix says `{}`",
                    package.name, row.dir
                ),
            ));
        }
        for dependency in &package.dependencies {
            let Some(target) = dependency
                .path
                .as_deref()
                .and_then(|dir| metadata.member_at(dir))
            else {
                continue;
            };
            // A crate's dev-dependency on itself (to turn on its own
            // features in its tests) is no edge between crates.
            if target.name == package.name {
                continue;
            }
            let ok = match &row.allowed {
                Allowed::Any => true,
                Allowed::Only(names) => names.contains(&target.name),
            };
            if !ok {
                let allowed = match &row.allowed {
                    Allowed::Only(names) if names.is_empty() => "no workspace crate".to_owned(),
                    _ => format!("only {}", row.written),
                };
                findings.push(Finding::new(
                    manifest.clone(),
                    format!(
                        "`{}` may not depend on `{}` (in {}); its row of the dependency matrix allows {allowed} (ADR-0005)",
                        package.name,
                        target.name,
                        dependency.table(),
                    ),
                ));
            }
        }
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::tests::{dependency, metadata, package};

    const DOC: &str = "\
# Architecture

## Dependency matrix

A crate may depend on the workspace crates in its row.

| Package | Directory | May depend on |
| :- | :- | :- |
| `softshell-core` | `crates/core` | — |
| `softshell-codec` | `crates/codec` | `core` |
| `softshell-txn` | `crates/txn` | `core`, `codec` |
| `xtask` | `xtask` | `core`, `codec` |
| `softshell-bench` | `bench` | any workspace crate |

The models test against a real engine.

## Workspace layout

| Package | Directory | May depend on |
| :- | :- | :- |
| `ignored` | `crates/ignored` | — |
";

    fn rows() -> Vec<Row> {
        let (rows, findings) = parse_matrix(DOC);
        assert_eq!(findings, []);
        rows
    }

    fn member(name: &str, dir: &str, deps: &[String]) -> String {
        package(name, dir, None, deps)
    }

    /// Every row of [`DOC`] as a member, with `extra` dependencies on
    /// `softshell-txn`.
    fn with_txn_deps(extra: &[String]) -> Metadata {
        let mut packages = Vec::new();
        let mut ids = Vec::new();
        for row in rows() {
            let deps = if row.package == "softshell-txn" {
                extra
            } else {
                &[]
            };
            packages.push(member(&row.package, &row.dir, deps));
            ids.push(format!("{}-id", row.package));
        }
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        metadata(&packages, &ids)
    }

    fn path_dep(name: &str, kind: Option<&str>, dir: &str) -> String {
        dependency(name, kind, Some(dir), None, "^0.1.0")
    }

    #[test]
    fn reads_the_matrix_by_directory_name() {
        let rows = rows();
        let summary: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.package.as_str(),
                    r.dir.as_str(),
                    r.allowed.clone(),
                    r.line,
                )
            })
            .collect();
        let only = |names: &[&str]| Allowed::Only(names.iter().map(|n| (*n).to_owned()).collect());
        assert_eq!(
            summary,
            [
                ("softshell-core", "crates/core", only(&[]), 9),
                (
                    "softshell-codec",
                    "crates/codec",
                    only(&["softshell-core"]),
                    10
                ),
                (
                    "softshell-txn",
                    "crates/txn",
                    only(&["softshell-core", "softshell-codec"]),
                    11
                ),
                (
                    "xtask",
                    "xtask",
                    only(&["softshell-core", "softshell-codec"]),
                    12
                ),
                ("softshell-bench", "bench", Allowed::Any, 13),
            ]
        );
        let crlf = parse_matrix(&DOC.replace('\n', "\r\n"));
        assert_eq!(crlf, (rows, vec![]));
    }

    #[test]
    fn the_real_matrix_reads() {
        let (rows, findings) = parse_matrix(include_str!("../../docs/01-architecture.md"));
        assert_eq!(findings, []);
        assert_eq!(rows.len(), 13);
        let xtask = rows.iter().find(|r| r.package == "xtask").unwrap();
        assert_eq!(xtask.dir, "xtask");
        assert_eq!(
            xtask.allowed,
            Allowed::Only(vec![
                "softshell-core".to_owned(),
                "softshell-codec".to_owned()
            ])
        );
        let cli = rows.iter().find(|r| r.package == "softshell-cli").unwrap();
        assert_eq!(
            cli.allowed,
            Allowed::Only(vec![
                "softshell-core".to_owned(),
                "softshell-codec".to_owned(),
                "softshelldb".to_owned()
            ])
        );
    }

    #[test]
    fn malformed_matrices_are_found() {
        let found = |doc: &str| -> Vec<String> {
            parse_matrix(doc)
                .1
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(
            found("# Architecture\n"),
            [
                "docs/01-architecture.md: has no `## Dependency matrix` section, which `layers` reads"
            ]
        );
        assert_eq!(
            found(
                "## Dependency matrix\n\nNo table.\n\n## Next\n| Package | Directory | May depend on |\n"
            ),
            [
                "docs/01-architecture.md:1: the dependency matrix must be a table whose columns are `Package`, `Directory`, `May depend on`"
            ]
        );
        assert_eq!(
            found("## Dependency matrix\n| Package | Dir | Uses |\n"),
            [
                "docs/01-architecture.md:2: the dependency matrix must be a table whose columns are `Package`, `Directory`, `May depend on`"
            ]
        );
        let doc = "\
## Dependency matrix
| Package | Directory | May depend on |
| :- | :- | :- |
| `a` | `crates/a` | — |
| b | `crates/b` | — |
| `c` | `crates/c` |
| `a` | `crates/a2` | — |
| `d` | `tools/a` | — |
| `e` | `crates/e` | `a`, `nope` |
| `f` | `crates/f` | a |
| `g` | `crates/g` | `a` and `e` |
";
        assert_eq!(
            found(doc),
            [
                "docs/01-architecture.md:5: a row of the dependency matrix must name a package and its directory, each in backticks",
                "docs/01-architecture.md:6: a row of the dependency matrix must name a package and its directory, each in backticks",
                "docs/01-architecture.md:7: `a` has two rows",
                "docs/01-architecture.md:8: two rows have the directory name `a`, which the matrix names crates by",
                "docs/01-architecture.md:9: in the row of `e`, \"`nope`\" is not a row's directory name in backticks",
                "docs/01-architecture.md:10: in the row of `f`, \"a\" is not a row's directory name in backticks",
                "docs/01-architecture.md:11: in the row of `g`, \"`a` and `e`\" is not a row's directory name in backticks",
            ]
        );
        // Only the rows that read are kept.
        let names: Vec<_> = parse_matrix(doc).0.into_iter().map(|r| r.package).collect();
        assert_eq!(names, ["a"]);
    }

    #[test]
    fn allowed_edges_pass() {
        let m = with_txn_deps(&[
            path_dep("softshell-codec", None, "crates/codec"),
            path_dep("softshell-core", Some("dev"), "crates/core"),
            dependency(
                "outside",
                None,
                None,
                Some("registry+https://github.com/rust-lang/crates.io-index"),
                "^1",
            ),
        ]);
        assert_eq!(check(&m, &rows()), []);
    }

    #[test]
    fn a_dev_dependency_on_itself_is_no_edge() {
        let m = with_txn_deps(&[path_dep("softshell-txn", Some("dev"), "crates/txn")]);
        assert_eq!(check(&m, &rows()), []);
    }

    #[test]
    fn forbidden_edges_of_every_kind_are_found() {
        let m = with_txn_deps(&[
            path_dep("xtask", None, "xtask"),
            path_dep("softshell-bench", Some("dev"), "bench"),
            path_dep("xtask", Some("build"), "xtask"),
        ]);
        let found: Vec<_> = check(&m, &rows()).iter().map(ToString::to_string).collect();
        assert_eq!(
            found,
            [
                "crates/txn/Cargo.toml: `softshell-txn` may not depend on `xtask` (in [dependencies]); its row of the dependency matrix allows only `core`, `codec` (ADR-0005)",
                "crates/txn/Cargo.toml: `softshell-txn` may not depend on `softshell-bench` (in [dev-dependencies]); its row of the dependency matrix allows only `core`, `codec` (ADR-0005)",
                "crates/txn/Cargo.toml: `softshell-txn` may not depend on `xtask` (in [build-dependencies]); its row of the dependency matrix allows only `core`, `codec` (ADR-0005)",
            ]
        );
        let (rows, _) = parse_matrix(DOC);
        let core_depends = metadata(
            &rows
                .iter()
                .map(|r| {
                    let deps = if r.package == "softshell-core" {
                        vec![path_dep("softshell-codec", None, "crates/codec")]
                    } else {
                        vec![]
                    };
                    member(&r.package, &r.dir, &deps)
                })
                .collect::<Vec<_>>(),
            &rows
                .iter()
                .map(|r| format!("{}-id", r.package))
                .collect::<Vec<_>>()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            check(&core_depends, &rows)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "crates/core/Cargo.toml: `softshell-core` may not depend on `softshell-codec` (in [dependencies]); its row of the dependency matrix allows no workspace crate (ADR-0005)"
            ]
        );
    }

    #[test]
    fn rows_and_members_must_match() {
        let m = metadata(
            &[
                member("softshell-core", "crates/core", &[]),
                member("softshell-codec", "crates/kodec", &[]),
                member("softshell-new", "crates/new", &[]),
            ],
            &[
                "softshell-core-id",
                "softshell-codec-id",
                "softshell-new-id",
            ],
        );
        let found: Vec<_> = check(&m, &rows()).iter().map(ToString::to_string).collect();
        assert_eq!(
            found,
            [
                "docs/01-architecture.md:11: the dependency matrix has a row for `softshell-txn`, which is not a workspace member",
                "docs/01-architecture.md:12: the dependency matrix has a row for `xtask`, which is not a workspace member",
                "docs/01-architecture.md:13: the dependency matrix has a row for `softshell-bench`, which is not a workspace member",
                "crates/kodec/Cargo.toml: `softshell-codec` is in `crates/kodec`, but its row of the dependency matrix says `crates/codec`",
                "crates/new/Cargo.toml: `softshell-new` has no row in the dependency matrix in docs/01-architecture.md (ADR-0005)",
            ]
        );
    }
}
