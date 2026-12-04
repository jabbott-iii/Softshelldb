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

//! `cargo xtask unsafe`: no crate contains `unsafe` code (ADR-0003, no
//! `unsafe` code).
//!
//! The compiler enforces the rule through `unsafe_code = "forbid"`; this
//! check keeps that lint in force and looks where the lint does not. It
//! reports:
//!
//! - `[workspace.lints.rust] unsafe_code` set to anything but `"forbid"`, a
//!   member without `[lints] workspace = true`, or a member with lints of
//!   its own;
//! - a crate root without `#![forbid(unsafe_code)]`, so that the rule holds
//!   even if a manifest drops the workspace's lints. Crate roots are the
//!   root files of every target but tests, benchmarks, and examples, which
//!   the lints and the scan below cover;
//! - in every Rust file Git lists, scanned with [`lexer`] so that text in
//!   comments and literals is not code: the `unsafe` keyword anywhere
//!   (blocks, functions, impls, traits, extern blocks, `#[unsafe(...)]`
//!   attributes); `asm!`, `global_asm!`, and `naked_asm!`, which are unsafe
//!   without the keyword; and the `unsafe_code` lint named anywhere but
//!   directly in a `deny` or `forbid` list;
//! - `unsafe` in the Rust examples of doc comments and `doc` attributes,
//!   which `cargo test` compiles and runs but the lint does not see. A `doc`
//!   attribute is a plain string literal, or `include_str!` of a file inside
//!   its crate, such as the README that `.claude/rules/rust.md` has every
//!   crate compile as doc tests; that file's examples are scanned too.
//!
//! What the compiler reads must also be what this check reads, so it
//! reports: a `#[path = …]` or `include!(…)` that does not name a relative
//! `.rs` file inside the crate as a plain string literal (or an `include`
//! that is renamed or passed to a macro); a macro that gives a module its
//! attributes from a fragment, or calls a macro it is given; a source that
//! is a symbolic link; a target whose root is not a `.rs` file inside its
//! package; and a member or target not on edition 2024, where
//! `#[no_mangle]`, `#[export_name]`, `#[link_section]`, and extern blocks
//! need the `unsafe` keyword.
//!
//! The [`DATA_DIRS`](crate::workspace::DATA_DIRS) are not scanned: they
//! hold data, and `xtask`'s fixture workspaces break the rule on purpose.

use std::collections::BTreeSet;

use crate::check::Finding;
use crate::error::XtaskError;
use crate::lexer::{self, Comment, Kind, Lexed, Token};
use crate::metadata::Metadata;
use crate::toml_keys;
use crate::workspace::{self, Workspace};

/// The edition every member and target must be on.
const EDITION: &str = "2024";

/// The target kinds that are not crate roots for the `forbid` rule.
const NOT_ROOTS: [&str; 3] = ["test", "bench", "example"];

/// A file a `doc` attribute includes, as `include_str!` names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DocInclude {
    /// The line of the attribute, from 1.
    pub(crate) line: usize,
    /// The path in the literal, relative to the file that names it.
    pub(crate) literal: String,
}

/// What [`audit`] finds in one file.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Audit {
    /// The problems.
    pub(crate) findings: Vec<Finding>,
    /// The files its `doc` attributes include, whose examples are code too.
    pub(crate) includes: Vec<DocInclude>,
    /// Whether it has `#![forbid(unsafe_code)]`.
    pub(crate) forbids: bool,
}

/// Runs the check over the workspace.
///
/// # Errors
///
/// [`XtaskError`] if the files cannot be listed or read, or cargo fails.
pub(crate) fn run(workspace: &Workspace) -> Result<Vec<Finding>, XtaskError> {
    let metadata = Metadata::load(workspace)?;
    let mut findings = check_targets(&metadata);
    findings.extend(check_lints(workspace, &metadata)?);
    let mut members = Vec::new();
    let mut roots = BTreeSet::new();
    for package in metadata.members() {
        let dir = metadata
            .relative(&package.dir)
            .ok_or_else(|| XtaskError::Shape {
                what: format!("package `{}`", package.name),
                detail: format!(
                    "its directory {} is outside the workspace root {}",
                    package.dir.display(),
                    metadata.root.display()
                ),
            })?;
        members.push(dir);
        for target in &package.targets {
            if !target.kinds.iter().any(|k| NOT_ROOTS.contains(&k.as_str()))
                && let Some(src) = metadata.relative(&target.src_path)
            {
                roots.insert(src);
            }
        }
    }
    let files = workspace.files()?;
    for link in &files.links {
        findings.push(Finding::new(
            link,
            "is a symbolic link: the compiler follows links and the source checks do not, so sources are regular files",
        ));
    }
    let mut included = BTreeSet::new();
    for path in &files.files {
        if !path.ends_with(".rs") || workspace::is_data(path) {
            continue;
        }
        let audit = audit(path, &workspace.read_text(path)?);
        findings.extend(audit.findings);
        if roots.contains(path) && !audit.forbids {
            findings.push(Finding::new(path, NO_FORBID));
        }
        let crate_dir = owner(&members, path).unwrap_or("");
        for include in audit.includes {
            match resolve_include(path, &include.literal, crate_dir) {
                Some(file) => {
                    included.insert(file);
                }
                None => findings.push(Finding::at_line(path, include.line, DOC_RULE)),
            }
        }
    }
    for file in included {
        let lines: Vec<(usize, String)> = workspace
            .read_text(&file)?
            .lines()
            .enumerate()
            .map(|(i, line)| (i + 1, line.to_owned()))
            .collect();
        findings.extend(markdown_examples(&file, &lines));
    }
    Ok(findings)
}

const NO_FORBID: &str = "is a crate root without `#![forbid(unsafe_code)]`, which every crate root has, so that the rule holds even without the workspace's lints (ADR-0003)";

const KEYWORD: &str = "`unsafe` code, which no crate may contain (ADR-0003, no `unsafe` code)";

const PATH_RULE: &str = "`#[path]` and `include!` may name only a relative `.rs` file inside the crate, as a plain string literal, so that the source checks read what the compiler reads";

const DOC_RULE: &str = "a `doc` attribute must be a plain string literal, or `include_str!` of a file inside its crate as a relative path in a plain string literal, so that the audit can read its examples";

/// The directory of the member that holds `path`: the longest member
/// directory that contains it, or `None` for a file in no member.
fn owner<'a>(members: &'a [String], path: &str) -> Option<&'a str> {
    members
        .iter()
        .filter(|dir| dir.is_empty() || path.starts_with(&format!("{dir}/")))
        .max_by_key(|dir| dir.len())
        .map(String::as_str)
}

/// The file `literal` names, relative to the root, when the file at `file`
/// names it in `include_str!`: only a relative path, without `\` or `:`,
/// that stays inside `crate_dir` (the root, when empty).
fn resolve_include(file: &str, literal: &str, crate_dir: &str) -> Option<String> {
    if literal.starts_with('/') || literal.contains(['\\', ':']) {
        return None;
    }
    let mut parts: Vec<&str> = file.split('/').collect();
    // The directory of the file that names it.
    parts.pop();
    for part in literal.split('/') {
        match part {
            "" => return None,
            "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    let resolved = parts.join("/");
    let inside = crate_dir.is_empty() || resolved.starts_with(&format!("{crate_dir}/"));
    inside.then_some(resolved)
}

/// Findings for the members' editions and target root files.
pub(crate) fn check_targets(metadata: &Metadata) -> Vec<Finding> {
    let mut findings = Vec::new();
    for package in metadata.members() {
        let manifest = metadata.display(&package.manifest);
        let name = &package.name;
        if package.edition != EDITION {
            findings.push(Finding::new(
                &manifest,
                format!(
                    "`{name}` is on edition {}; every crate is on {EDITION}, where unsafe attributes and extern blocks need the `unsafe` keyword",
                    package.edition
                ),
            ));
        }
        let dir = metadata.relative(&package.dir);
        for target in &package.targets {
            let src = metadata.display(&target.src_path);
            if target.edition != EDITION {
                findings.push(Finding::new(
                    &manifest,
                    format!(
                        "the target `{src}` is on edition {}; every target is on {EDITION}",
                        target.edition
                    ),
                ));
            }
            let inside = match (&dir, metadata.relative(&target.src_path)) {
                (Some(dir), Some(rel)) => dir.is_empty() || rel.starts_with(&format!("{dir}/")),
                _ => false,
            };
            if !src.ends_with(".rs") || !inside {
                findings.push(Finding::new(
                    &manifest,
                    format!(
                        "the target root `{src}` must be a `.rs` file inside `{name}`'s directory, where the source checks read it"
                    ),
                ));
            }
        }
    }
    findings
}

/// Findings for lints: every member takes the workspace's, and the
/// workspace's `unsafe_code` is `forbid`.
fn check_lints(workspace: &Workspace, metadata: &Metadata) -> Result<Vec<Finding>, XtaskError> {
    let mut findings = Vec::new();
    let root = workspace.read_text("Cargo.toml")?;
    findings.extend(check_workspace_lints("Cargo.toml", &root));
    for package in metadata.members() {
        let Some(path) = metadata.relative(&package.manifest) else {
            continue;
        };
        findings.extend(check_member_lints(&path, &workspace.read_text(&path)?));
    }
    Ok(findings)
}

/// A finding unless the workspace manifest `text` sets `unsafe_code` to
/// `forbid`, as a string or as a table's `level`.
pub(crate) fn check_workspace_lints(path: &str, text: &str) -> Option<Finding> {
    let keys = match toml_keys::keys(text) {
        Ok(keys) => keys,
        Err(err) => return Some(unreadable(path, &err)),
    };
    let lint = ["workspace", "lints", "rust", "unsafe_code"];
    // `unsafe_code = "forbid"`, or `level = "forbid"` in its table.
    let level = |path: &[String]| match path.split_last() {
        Some((last, table)) if last == "level" => *table == lint,
        _ => *path == lint,
    };
    let forbidden = keys
        .iter()
        .any(|k| level(&k.path) && toml_keys::string_value(&k.value).as_deref() == Some("forbid"));
    (!forbidden).then(|| {
        Finding::new(
            path,
            "`[workspace.lints.rust] unsafe_code` must stay `\"forbid\"` (ADR-0003)",
        )
    })
}

/// Findings unless the member manifest `text` has `[lints] workspace = true`
/// and no lints of its own.
pub(crate) fn check_member_lints(path: &str, text: &str) -> Vec<Finding> {
    let keys = match toml_keys::keys(text) {
        Ok(keys) => keys,
        Err(err) => return vec![unreadable(path, &err)],
    };
    let mut findings = Vec::new();
    let mut takes_workspace = false;
    for key in &keys {
        match key.path.as_slice() {
            [lints] if lints == "lints" => {}
            [lints, workspace] if lints == "lints" && workspace == "workspace" => {
                takes_workspace = key.value == "true";
            }
            [lints, ..] if lints == "lints" => findings.push(Finding::at_line(
                path,
                key.line,
                "a member takes the workspace's lints only (`[lints] workspace = true`), so that `unsafe_code` stays `forbid` (ADR-0003)",
            )),
            _ => {}
        }
    }
    if !takes_workspace {
        findings.push(Finding::new(
            path,
            "needs `[lints] workspace = true`, so that the workspace's `unsafe_code = \"forbid\"` applies (ADR-0003)",
        ));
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

/// What one Rust file, `source`, at `path`, holds against the rule.
pub(crate) fn audit(path: &str, source: &str) -> Audit {
    let lexed = match lexer::lex(source) {
        Ok(lexed) => lexed,
        Err(err) => {
            return Audit {
                findings: vec![Finding::at_line(
                    path,
                    err.line,
                    format!("cannot scan for `unsafe`: this {} never ends", err.what),
                )],
                ..Audit::default()
            };
        }
    };
    let tokens = &lexed.tokens;
    let attributes = attribute_mask(tokens);
    let mut findings = Vec::new();
    let mut found =
        |line: usize, message: &str| findings.push(Finding::at_line(path, line, message));
    for (i, token) in tokens.iter().enumerate() {
        let next = |n: usize| tokens.get(i + n);
        let in_attribute = attributes.get(i).copied().unwrap_or(false);
        if token.kind == Kind::Ident && token.text == "unsafe" {
            found(token.line, KEYWORD);
            continue;
        }
        if !matches!(token.kind, Kind::Ident | Kind::RawIdent) {
            continue;
        }
        match name(token) {
            "unsafe_code" if !(in_attribute && in_deny_list(tokens, i)) => found(
                token.line,
                "the `unsafe_code` lint may be named only in a `deny` or `forbid` attribute (ADR-0003)",
            ),
            "global_asm" | "naked_asm" | "asm" if names_builtin(tokens, i) => found(
                token.line,
                "inline assembly is `unsafe` code, which no crate may contain (ADR-0003)",
            ),
            "path" if in_attribute && next(1).is_some_and(|t| is_punct(t, "=")) => {
                if !next(2).is_some_and(is_local_rs_literal) {
                    found(token.line, PATH_RULE);
                }
            }
            "include" if names_builtin(tokens, i) => {
                let call = next(1).is_some_and(|t| is_punct(t, "!"))
                    && next(2).is_some_and(|t| matches!(t.text, "(" | "[" | "{"))
                    && next(3).is_some_and(is_local_rs_literal)
                    && next(4).is_some_and(|t| matches!(t.text, ")" | "]" | "}"));
                if !call {
                    found(token.line, PATH_RULE);
                }
            }
            "macro_rules" if next(1).is_some_and(|t| is_punct(t, "!")) => {
                for (line, message) in macro_findings(tokens, i) {
                    found(line, message);
                }
            }
            _ => {}
        }
    }
    let (examples, includes) = doc_examples(path, &lexed, &attributes);
    findings.extend(examples);
    Audit {
        findings,
        includes,
        forbids: forbids_unsafe(tokens),
    }
}

fn is_punct(token: &Token<'_>, text: &str) -> bool {
    token.kind == Kind::Punct && token.text == text
}

/// An identifier's name: `r#path` is `path`, as rustc reads it.
fn name<'a>(token: &Token<'a>) -> &'a str {
    match token.kind {
        Kind::RawIdent => token.text.strip_prefix("r#").unwrap_or(token.text),
        Kind::Ident => token.text,
        _ => "",
    }
}

/// Whether `tokens` hold the inner attribute `#![forbid(…)]` with
/// `unsafe_code` directly in its list.
fn forbids_unsafe(tokens: &[Token<'_>]) -> bool {
    let punct = |i: usize, text: &str| tokens.get(i).is_some_and(|t| is_punct(t, text));
    (0..tokens.len()).any(|i| {
        let open = i + 4;
        punct(i, "#")
            && punct(i + 1, "!")
            && punct(i + 2, "[")
            && tokens.get(i + 3).is_some_and(|t| name(t) == "forbid")
            && punct(open, "(")
            && closing(tokens, open).is_some_and(|close| {
                (open + 1..close).any(|j| {
                    tokens.get(j).is_some_and(|t| name(t) == "unsafe_code")
                        && (punct(j - 1, "(") || punct(j - 1, ","))
                })
            })
    })
}

/// Whether `token` is a plain string literal naming a relative `.rs` path
/// that does not leave its directory.
fn is_local_rs_literal(token: &Token<'_>) -> bool {
    let Some(path) = token
        .text
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
    else {
        return false;
    };
    token.kind == Kind::Literal
        && path.ends_with(".rs")
        && !path.starts_with('/')
        && !path.contains(['\\', ':'])
        && path.split('/').all(|part| part != ".." && !part.is_empty())
}

/// Whether the identifier at `at` can name a built-in macro: it is
/// called (`include!`), reached by a path (`core::include`), or renamed
/// (`include as inc`). A variable of that name is none of these.
fn names_builtin(tokens: &[Token<'_>], at: usize) -> bool {
    let punct = |i: usize, text: &str| tokens.get(i).is_some_and(|t| is_punct(t, text));
    punct(at + 1, "!")
        || (at >= 2 && punct(at - 1, ":") && punct(at - 2, ":"))
        || tokens.get(at + 1).is_some_and(|t| name(t) == "as")
}

/// Whether `tokens[at]` sits directly in the list of a `deny(…)` or
/// `forbid(…)`.
fn in_deny_list(tokens: &[Token<'_>], at: usize) -> bool {
    let mut depth = 0usize;
    let mut i = at;
    while i > 0 {
        i -= 1;
        let Some(token) = tokens.get(i) else {
            return false;
        };
        if is_punct(token, ")") {
            depth += 1;
        } else if is_punct(token, "(") {
            if depth == 0 {
                return i
                    .checked_sub(1)
                    .and_then(|before| tokens.get(before))
                    .is_some_and(|t| matches!(name(t), "deny" | "forbid"));
            }
            depth -= 1;
        } else if !(matches!(token.kind, Kind::Ident | Kind::RawIdent)
            || is_punct(token, ",")
            || is_punct(token, ":"))
        {
            // Lint lists hold only names (`clippy::x`) and commas.
            return false;
        }
    }
    false
}

/// For each token, whether it is part of an attribute (`#[…]`, `#![…]`).
fn attribute_mask(tokens: &[Token<'_>]) -> Vec<bool> {
    let mut mask = vec![false; tokens.len()];
    let mut i = 0;
    while i < tokens.len() {
        match attribute_end(tokens, i) {
            Some(end) => {
                for flag in mask.get_mut(i..=end).unwrap_or(&mut []) {
                    *flag = true;
                }
                i = end + 1;
            }
            None => i += 1,
        }
    }
    mask
}

/// If `tokens[at]` starts an attribute (`#[` or `#![`), the index of its
/// closing `]`.
fn attribute_end(tokens: &[Token<'_>], at: usize) -> Option<usize> {
    let punct = |i: usize, text: &str| tokens.get(i).is_some_and(|t| is_punct(t, text));
    if !punct(at, "#") {
        return None;
    }
    let open = if punct(at + 1, "[") {
        at + 1
    } else if punct(at + 1, "!") && punct(at + 2, "[") {
        at + 2
    } else {
        return None;
    };
    closing(tokens, open)
}

/// The index of the bracket that closes the one at `open`.
fn closing(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let (opener, closer) = match tokens.get(open)?.text {
        "[" => ("[", "]"),
        "(" => ("(", ")"),
        "{" => ("{", "}"),
        _ => return None,
    };
    let mut depth = 0usize;
    for (i, token) in tokens.iter().enumerate().skip(open) {
        if is_punct(token, opener) {
            depth += 1;
        } else if is_punct(token, closer) {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// Findings for the `macro_rules!` at `at`: none may give a module
/// attributes from a fragment or call a macro it is given.
fn macro_findings(tokens: &[Token<'_>], at: usize) -> Vec<(usize, &'static str)> {
    let mut findings = Vec::new();
    let line = tokens.get(at).map_or(0, |t| t.line);
    // The body is the first bracket after `macro_rules!` and its name
    // (which a macro that writes macros gives as `$name`).
    let body = (at + 2..tokens.len().min(at + 5))
        .find(|&i| {
            tokens
                .get(i)
                .is_some_and(|t| matches!(t.text, "{" | "(" | "[") && t.kind == Kind::Punct)
        })
        .and_then(|open| Some((open, closing(tokens, open)?)));
    let Some((open, close)) = body else {
        findings.push((
            line,
            "cannot find this macro's body, so the audit cannot read it",
        ));
        return findings;
    };
    let body = tokens.get(open..close).unwrap_or(&[]);
    let has_mod = body.iter().any(|t| name(t) == "mod");
    for (i, t) in body.iter().enumerate() {
        let after = |n: usize| body.get(i + n);
        let fragment_attribute = is_punct(t, "#")
            && after(1).is_some_and(|t| is_punct(t, "["))
            && after(2).is_some_and(|t| is_punct(t, "$"));
        if fragment_attribute && has_mod {
            findings.push((
                t.line,
                "a macro may not give a module attributes from a fragment: a `path` could hide in it",
            ));
        }
        let calls_fragment = is_punct(t, "$")
            && after(1).is_some_and(|t| matches!(t.kind, Kind::Ident | Kind::RawIdent))
            && after(2).is_some_and(|t| is_punct(t, "!"));
        if calls_fragment {
            findings.push((
                t.line,
                "a macro may not call a macro it is given: it could be `include!`",
            ));
        }
    }
    findings
}

/// A piece of documentation: a doc comment or a `doc` attribute.
struct DocPiece {
    /// Whether it documents the enclosing item (`//!`, `#![doc]`).
    inner: bool,
    /// Where it starts and ends in the source.
    start: usize,
    end: usize,
    /// Its lines of text and their lines in the file.
    lines: Vec<(usize, String)>,
}

/// `unsafe` in the Rust examples of the documentation, which rustdoc
/// compiles as doctests, and `doc` attributes the audit cannot read; and
/// the files that `#[doc = include_str!(…)]` attributes name, whose
/// examples the caller scans.
fn doc_examples(
    path: &str,
    lexed: &Lexed<'_>,
    attributes: &[bool],
) -> (Vec<Finding>, Vec<DocInclude>) {
    let mut findings = Vec::new();
    let mut includes = Vec::new();
    let mut pieces = Vec::new();
    for comment in &lexed.comments {
        if let Some(piece) = comment_piece(comment) {
            pieces.push(piece);
        }
    }
    let tokens = &lexed.tokens;
    for (i, token) in tokens.iter().enumerate() {
        if name(token) != "doc"
            || !attributes.get(i).copied().unwrap_or(false)
            || !tokens.get(i + 1).is_some_and(|t| is_punct(t, "="))
        {
            continue;
        }
        let value = tokens.get(i + 2).filter(|t| t.kind == Kind::Literal);
        let Some(text) = value.and_then(|t| lexer::string_value(t.text)) else {
            match included_file(tokens, i + 2) {
                Some(literal) => includes.push(DocInclude {
                    line: token.line,
                    literal,
                }),
                None => findings.push(Finding::at_line(path, token.line, DOC_RULE)),
            }
            continue;
        };
        // The attribute's `#`, and whether it is `#!`.
        let hash = (0..i).rev().find(|&j| {
            tokens.get(j).is_some_and(|t| is_punct(t, "#"))
                && attribute_end(tokens, j).is_some_and(|end| end > i)
        });
        let Some(hash) = hash else {
            continue;
        };
        let end = attribute_end(tokens, hash)
            .and_then(|e| tokens.get(e))
            .map_or(token.offset, |t| t.offset);
        // A literal on one line keeps every line of its text there; one
        // that spans lines spreads them as written.
        let (first, spans) = value.map_or((token.line, false), |t| (t.line, t.text.contains('\n')));
        pieces.push(DocPiece {
            inner: tokens.get(hash + 1).is_some_and(|t| is_punct(t, "!")),
            start: tokens.get(hash).map_or(token.offset, |t| t.offset),
            end,
            lines: text
                .lines()
                .enumerate()
                .map(|(n, l)| (if spans { first + n } else { first }, l.to_owned()))
                .collect(),
        });
    }
    pieces.sort_by_key(|p| p.start);
    // rustdoc joins every piece of an item's documentation, whatever comes
    // between them, except code.
    let mut block: Vec<(usize, String)> = Vec::new();
    let mut previous: Option<&DocPiece> = None;
    for piece in &pieces {
        let joined = previous.is_some_and(|p| {
            p.inner == piece.inner
                && tokens
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.offset > p.end && t.offset < piece.start)
                    .all(|(j, _)| attributes.get(j).copied().unwrap_or(false))
        });
        if !joined {
            findings.extend(markdown_examples(path, &block));
            block.clear();
        }
        block.extend(piece.lines.iter().cloned());
        previous = Some(piece);
    }
    findings.extend(markdown_examples(path, &block));
    (findings, includes)
}

/// If `tokens[at..]` is `include_str!("…")` with a plain string literal,
/// the literal's value.
fn included_file(tokens: &[Token<'_>], at: usize) -> Option<String> {
    let token = |n: usize| tokens.get(at + n);
    let call = token(0).is_some_and(|t| t.kind == Kind::Ident && t.text == "include_str")
        && token(1).is_some_and(|t| is_punct(t, "!"))
        && token(2).is_some_and(|t| is_punct(t, "("))
        && token(4).is_some_and(|t| is_punct(t, ")"));
    let literal = token(3).filter(|t| t.kind == Kind::Literal && t.text.starts_with('"'))?;
    if call {
        lexer::string_value(literal.text)
    } else {
        None
    }
}

/// The doc piece of `comment`, if it is a doc comment.
fn comment_piece(comment: &Comment<'_>) -> Option<DocPiece> {
    let text = comment.text;
    if !lexer::is_doc_comment(text) {
        return None;
    }
    let inner = text.starts_with("//!") || text.starts_with("/*!");
    let body = text.get(3..).unwrap_or("");
    let lines = if text.starts_with("//") {
        vec![(comment.line, body.trim_end_matches('\r').to_owned())]
    } else {
        let body = body.strip_suffix("*/").unwrap_or(body);
        body.lines()
            .enumerate()
            .map(|(i, line)| {
                let trimmed = line.trim_start();
                let line = trimmed.strip_prefix('*').unwrap_or(line);
                (comment.line + i, line.to_owned())
            })
            .collect()
    };
    Some(DocPiece {
        inner,
        start: comment.offset,
        end: comment.offset + text.len(),
        lines,
    })
}

/// `unsafe` in the Rust code blocks of one item's documentation, `lines`:
/// fenced blocks (of three or more backticks or tildes) whose info string
/// makes them Rust, and indented blocks, as rustdoc reads Markdown.
fn markdown_examples(path: &str, lines: &[(usize, String)]) -> Vec<Finding> {
    // rustdoc removes the indentation every line shares.
    let indent = lines
        .iter()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(_, l)| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut findings = Vec::new();
    let mut code: Vec<(usize, &str)> = Vec::new();
    // An open fence: its character, its length, and whether it is Rust
    // that rustdoc compiles.
    let mut fence: Option<(char, usize, bool)> = None;
    // An open indented block, and the indentation it is measured from.
    let mut indented: Option<usize> = None;
    // The content indentation of the list item being read, if any: code
    // inside it is indented from there.
    let mut list: Option<usize> = None;
    let mut after_blank = true;
    for (line, text) in lines {
        let text = text.get(indent..).unwrap_or_else(|| text.trim_start());
        let trimmed = text.trim_start();
        let leading = text.len() - trimmed.len();
        if let Some((c, len, compiled)) = fence {
            let run = trimmed.chars().take_while(|&x| x == c).count();
            if run >= len && trimmed.get(run..).unwrap_or("").trim().is_empty() {
                if compiled {
                    findings.extend(scan_example(path, &code));
                }
                code.clear();
                fence = None;
            } else if compiled {
                code.push((*line, hide_marker(text)));
            }
            continue;
        }
        if let Some(base) = indented {
            if leading >= base + 4 || trimmed.is_empty() {
                code.push((*line, text.get(base + 4..).unwrap_or("")));
                continue;
            }
            findings.extend(scan_example(path, &code));
            code.clear();
            indented = None;
        }
        let base = list.unwrap_or(0);
        let opener = ['`', '~'].into_iter().find_map(|c| {
            let run = trimmed.chars().take_while(|&x| x == c).count();
            (run >= 3 && leading < base + 4).then_some((c, run))
        });
        if let Some((c, run)) = opener {
            let info = trimmed.get(run..).unwrap_or("");
            if c == '~' || !info.contains('`') {
                fence = Some((c, run, is_rust_info(info) && !is_ignored(info)));
                after_blank = false;
                continue;
            }
        }
        if leading >= base + 4 && after_blank && !trimmed.is_empty() {
            indented = Some(base);
            code.push((*line, text.get(base + 4..).unwrap_or("")));
            continue;
        }
        if !trimmed.is_empty() {
            match list_item(trimmed) {
                Some(marker) => list = Some(leading + marker),
                None if after_blank && leading < base => list = None,
                None => {}
            }
        }
        after_blank = trimmed.is_empty();
    }
    if fence.is_some_and(|(_, _, compiled)| compiled) || indented.is_some() {
        findings.extend(scan_example(path, &code));
    }
    findings
}

/// If `line` starts a list item (`- `, `* `, `+ `, `1. `, `1) `), the
/// width of its marker and the spaces after it.
fn list_item(line: &str) -> Option<usize> {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let marker = match line.as_bytes().get(digits) {
        Some(b'.' | b')') if (1..=9).contains(&digits) => digits + 1,
        Some(b'-' | b'*' | b'+') if digits == 0 => 1,
        _ => return None,
    };
    let rest = line.get(marker..)?;
    let spaces = rest.len() - rest.trim_start_matches(' ').len();
    (spaces >= 1 || rest.is_empty()).then_some(marker + spaces.clamp(1, 4))
}

/// Whether a fence's info string marks its block `ignore`, which rustdoc
/// neither compiles nor runs (`ignore-<target>` it does elsewhere).
fn is_ignored(info: &str) -> bool {
    info.split(|c: char| c == ',' || c.is_whitespace())
        .any(|word| word == "ignore")
}

/// Whether a fence's info string makes its block Rust, as rustdoc reads
/// it: empty, naming `rust`, or naming only rustdoc's own attributes.
/// `{…}` groups are classes, not languages.
fn is_rust_info(info: &str) -> bool {
    let mut words = Vec::new();
    let mut depth = 0usize;
    let mut word = String::new();
    for c in info.chars() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ if depth > 0 => {}
            c if c == ',' || c.is_whitespace() => words.push(std::mem::take(&mut word)),
            c => word.push(c),
        }
    }
    words.push(word);
    let words: Vec<&String> = words.iter().filter(|w| !w.is_empty()).collect();
    words.iter().any(|w| *w == "rust")
        || words.iter().all(|word| {
            matches!(
                word.as_str(),
                "ignore"
                    | "no_run"
                    | "should_panic"
                    | "compile_fail"
                    | "test_harness"
                    | "standalone_crate"
            ) || word.starts_with("edition")
                || word.starts_with("ignore-")
                || (word.starts_with('E')
                    && word
                        .get(1..)
                        .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
        })
}

/// A doctest line without rustdoc's hiding `#`: `# use x;` is `use x;`.
fn hide_marker(line: &str) -> &str {
    let trimmed = line.trim_start();
    if trimmed == "#" {
        ""
    } else {
        trimmed.strip_prefix("# ").unwrap_or(line)
    }
}

/// `unsafe` in one doc example: `code` holds its lines and their lines in
/// the file.
fn scan_example(path: &str, code: &[(usize, &str)]) -> Vec<Finding> {
    let text: Vec<&str> = code.iter().map(|(_, line)| *line).collect();
    let file_line = |n: usize| code.get(n.saturating_sub(1)).map_or(0, |(line, _)| *line);
    match lexer::lex(&text.join("\n")) {
        Ok(lexed) => lexed
            .tokens
            .iter()
            .filter(|t| t.kind == Kind::Ident && t.text == "unsafe")
            .map(|t| {
                Finding::at_line(
                    path,
                    file_line(t.line),
                    "`unsafe` in a doc example, which `cargo test` compiles and runs (ADR-0003)",
                )
            })
            .collect(),
        Err(err) => vec![Finding::at_line(
            path,
            file_line(err.line),
            format!(
                "cannot scan this doc example for `unsafe`: a {} never ends",
                err.what
            ),
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::tests::{metadata, package, package_with, target};

    fn lines_of(path: &str, source: &str) -> Vec<usize> {
        let found = audit(path, source);
        let crlf = audit(path, &source.replace('\n', "\r\n"));
        assert_eq!(found, crlf, "CRLF line endings change nothing");
        let mut lines: Vec<usize> = found
            .findings
            .iter()
            .map(|f| {
                let line = f.location.rsplit(':').next().unwrap();
                line.parse().unwrap()
            })
            .collect();
        lines.sort_unstable();
        lines
    }

    const TXN: &str = "crates/txn/src/lib.rs";

    #[test]
    fn unsafe_is_found_wherever_it_is() {
        let source = "\
fn f() {
    // SAFETY: a comment does not make it allowed
    unsafe { g() }
}
unsafe fn h() {}
unsafe impl Send for S {}
unsafe trait T {}
unsafe extern \"C\" {}
#[unsafe(no_mangle)]
fn k() {}
core::arch::global_asm!(\"nop\");
use core::arch::naked_asm as n;
let asm = 1;
";
        assert_eq!(lines_of(TXN, source), [3, 5, 6, 7, 8, 9, 11, 12]);
        let found = audit(TXN, source);
        assert_eq!(
            found.findings[0].to_string(),
            "crates/txn/src/lib.rs:3: `unsafe` code, which no crate may contain (ADR-0003, no `unsafe` code)"
        );
        assert_eq!(
            found.findings.last().map(ToString::to_string).as_deref(),
            Some(
                "crates/txn/src/lib.rs:12: inline assembly is `unsafe` code, which no crate may contain (ADR-0003)"
            )
        );
    }

    #[test]
    fn invisible_whitespace_does_not_hide_unsafe() {
        for space in ['\u{200e}', '\u{2028}', '\u{85}'] {
            let source = format!(
                "fn f() {{ {space}unsafe{space}{{ g() }} }}\n#[allow({space}unsafe_code)]\nfn h() {{}}\n"
            );
            assert_eq!(lines_of(TXN, &source), [1, 2], "{space:?}");
        }
    }

    #[test]
    fn text_that_is_not_code_is_not_found() {
        let source = "\
//! Splitting needs `unsafe` or an unstable API.
/* unsafe { } */
/**/ const Z: u8 = 0; /***/
const A: &str = \"unsafe { }\";
const B: &str = r#\"unsafe { }\"#;
const C: char = '\"';
const D: u8 = b'\"';
const E: &str = r##\"unsafe \"# unsafe\"##;
const F: &[u8] = br#\"unsafe\"#;
const G: &CStr = cr\"unsafe\";
const H: char = '🦀';
let r#unsafe = 1;
#![deny(unsafe_code)]
#![forbid(clippy::x, unsafe_code)]
#![cfg_attr(test, deny(unsafe_code))]
let s = include_str!(\"../data.json\");
let included = 1;
";
        assert_eq!(audit("crates/core/src/cli.rs", source).findings, []);
    }

    #[test]
    fn naming_the_unsafe_code_lint_is_found() {
        let source = "\
#![allow(unsafe_code)]
#![cfg_attr(test, allow(dead_code, unsafe_code))]
#[expect(unsafe_code)]
#[warn(unsafe_code)]
#![allow(r#unsafe_code)]
lint!(unsafe_code);
lint!(deny(unsafe_code) mod m {});
#![deny(unsafe_code)]
#![r#deny(r#unsafe_code)]
#![allow(dead_code)]
// #![allow(unsafe_code)]
";
        assert_eq!(lines_of("xtask/src/main.rs", source), [1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(
            audit("xtask/src/main.rs", source).findings[0].to_string(),
            "xtask/src/main.rs:1: the `unsafe_code` lint may be named only in a `deny` or `forbid` attribute (ADR-0003)"
        );
    }

    #[test]
    fn crate_roots_must_forbid_unsafe_code() {
        for (source, forbids) in [
            ("#![forbid(unsafe_code)]\n", true),
            ("//! Docs.\n#![forbid(unsafe_code)]\nfn f() {}\n", true),
            ("#![forbid(missing_docs, unsafe_code)]\n", true),
            ("#! [ forbid ( unsafe_code ) ]\n", true),
            ("#![r#forbid(r#unsafe_code)]\n", true),
            ("", false),
            ("fn f() {}\n", false),
            ("#![deny(unsafe_code)]\n", false),
            ("#[forbid(unsafe_code)]\nfn f() {}\n", false),
            ("#![cfg_attr(not(test), forbid(unsafe_code))]\n", false),
            ("#![forbid(clippy::unsafe_code)]\n", false),
            ("#![forbid(missing_docs)]\n", false),
            ("// #![forbid(unsafe_code)]\n", false),
            ("const S: &str = \"#![forbid(unsafe_code)]\";\n", false),
        ] {
            assert_eq!(audit(TXN, source).forbids, forbids, "{source}");
        }
    }

    #[test]
    fn files_the_audit_cannot_read_are_found() {
        let source = "\
#[path = \"raw.txt\"]
mod a;
#[cfg_attr(windows, path = \"../../platform/src/raw.rs\")]
mod b;
#[path = \"/tmp/x.rs\"]
mod c;
#[path = \"os/windows.rs\"]
mod d;
include!(\"gen.inc\");
include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));
include!(\"tables.rs\");
let path = \"not an attribute\";
#[r#path = \"raw.txt\"]
mod e;
r#include!(\"raw.txt\");
use core::include as inc;
use std::{include as inc2};
let include = true;
f(include, asm);
";
        assert_eq!(
            lines_of("crates/graph/src/lib.rs", source),
            [1, 3, 5, 9, 10, 13, 15, 16, 17]
        );
        assert_eq!(
            audit("crates/graph/src/lib.rs", source).findings[0].message,
            PATH_RULE
        );
    }

    #[test]
    fn macros_that_could_hide_a_file() {
        let source = "\
macro_rules! module {
    ($attr:meta, $name:ident) => {
        #[$attr]
        mod $name;
    };
}
macro_rules! call {
    ($m:ident, $a:expr) => {
        $m!($a)
    };
}
macro_rules! forward {
    ($(#[$meta:meta])* $item:item) => {
        $(#[$meta])* $item
    };
}
macro_rules!
";
        assert_eq!(lines_of(TXN, source), [3, 9, 17]);
    }

    #[test]
    fn doc_examples_are_code() {
        let source = "\
//! Module docs.
//!
//! ```
//! # fn main() {
//! let x = unsafe { f() };
//! # }
//! ```
//!
//! ```text
//! unsafe { prose }
//! ```
/// An item.
///
/// ```no_run,edition2024
/// unsafe { g() }
/// ```
/// ~~~
/// // unsafe in a comment of an example
/// let s = \"unsafe\";
/// ~~~
fn item() {}
/**
 * ```
 * unsafe { h() }
 * ```
 */
fn other() {}
/// Prose may say unsafe.
fn third() {}
/// ```
// a plain comment between doc lines
/// unsafe { i() }
#[inline]
/// ```
fn fourth() {}
/// ````rust,foo {.class}
/// unsafe { j() }
/// ````
fn fifth() {}
/// Indented:
///
///     unsafe { k() }
fn sixth() {}
#[doc = \"```\\nunsafe { l() }\\n```\"]
fn seventh() {}
#[doc = include_str!(\"../README.md\")]
fn eighth() {}
/// ```text,rust
/// unsafe { m() }
/// ```
fn ninth() {}
";
        assert_eq!(lines_of(TXN, source), [5, 15, 24, 32, 37, 42, 44, 49]);
        assert_eq!(
            audit(TXN, source).findings[0].to_string(),
            "crates/txn/src/lib.rs:5: `unsafe` in a doc example, which `cargo test` compiles and runs (ADR-0003)"
        );
        assert_eq!(
            audit(TXN, source).includes,
            [DocInclude {
                line: 46,
                literal: "../README.md".to_owned()
            }]
        );
    }

    #[test]
    fn doc_attributes_the_audit_cannot_read_are_found() {
        let source = "\
#[doc = include_str!(concat!(\"../\", \"README.md\"))]
struct A;
#[doc = include_str!(r\"../README.md\")]
struct B;
#[doc = include_str!(\"../README.md\", extra)]
struct C;
#[doc = concat!(\"a\", \"b\")]
struct D;
#![doc = include_str!(\"../README.md\")]
#[doc = core::include_str!(\"../README.md\")]
struct E;
";
        let found = audit(TXN, source);
        let lines: Vec<_> = found.findings.iter().map(|f| f.location.as_str()).collect();
        assert_eq!(
            lines,
            [1, 3, 5, 7, 10].map(|l| format!("crates/txn/src/lib.rs:{l}"))
        );
        assert!(found.findings.iter().all(|f| f.message == DOC_RULE));
        assert_eq!(
            found.includes,
            [DocInclude {
                line: 9,
                literal: "../README.md".to_owned()
            }]
        );
    }

    #[test]
    fn included_doc_files_stay_inside_their_crate() {
        let lib = "crates/txn/src/lib.rs";
        let txn = "crates/txn";
        assert_eq!(
            resolve_include(lib, "../README.md", txn).as_deref(),
            Some("crates/txn/README.md")
        );
        assert_eq!(
            resolve_include(lib, "./docs/../../README.md", txn).as_deref(),
            Some("crates/txn/README.md")
        );
        assert_eq!(
            resolve_include(lib, "guide.md", txn).as_deref(),
            Some("crates/txn/src/guide.md")
        );
        for outside in [
            "../../core/README.md",
            "../../../README.md",
            "../../../../../etc/passwd",
            "/etc/passwd",
            "..\\README.md",
            "C:/README.md",
            "a//b.md",
            "",
        ] {
            assert_eq!(resolve_include(lib, outside, txn), None, "{outside}");
        }
        // A file in no member may include anything inside the root.
        assert_eq!(
            resolve_include("tools/gen.rs", "../README.md", "").as_deref(),
            Some("README.md")
        );
        assert_eq!(resolve_include("tools/gen.rs", "../../x.md", ""), None);
    }

    #[test]
    fn doc_examples_as_rustdoc_reads_them() {
        let source = "\
/// Steps:
///
/// 1. Call `prepare` first.
///
///     This paragraph belongs to the item, and mentions unsafe code.
///
/// 2. Then `commit`.
///
///         let x = unsafe { inside_the_list() };
///
/// - A nested item:
///     ```
///     unsafe { fenced_in_the_list() }
///     ```
///
/// Out of the list again:
///
///     unsafe { indented_again() }
///
/// ```ignore
/// unsafe { never_compiled() }
/// ```
///
/// ```ignore-windows
/// unsafe { compiled_elsewhere() }
/// ```
fn item() {}
";
        assert_eq!(lines_of(TXN, source), [9, 13, 18, 25]);
        assert_eq!(list_item("1. x"), Some(3));
        assert_eq!(list_item("- x"), Some(2));
        assert_eq!(list_item("10) x"), Some(4));
        assert_eq!(list_item("-x"), None);
        assert_eq!(list_item("1.5 apples"), None);
    }

    #[test]
    fn markdown_files_are_scanned_like_docs() {
        let readme: Vec<(usize, String)> = "\
# softshell-txn

```toml
[dependencies]
softshell-txn = \"0.1\"
```

```rust
let x = unsafe { f() };
```

```bash
unsafe
```
"
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l.to_owned()))
        .collect();
        assert_eq!(
            markdown_examples("crates/txn/README.md", &readme)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "crates/txn/README.md:9: `unsafe` in a doc example, which `cargo test` compiles and runs (ADR-0003)"
            ]
        );
    }

    #[test]
    fn unterminated_files_are_reported_not_passed() {
        let found = audit(TXN, "fn f() {}\n/* unsafe { }");
        assert_eq!(
            found
                .findings
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["crates/txn/src/lib.rs:2: cannot scan for `unsafe`: this block comment never ends"]
        );
        assert!(!found.forbids);
        let found = audit(TXN, "/// ```\n/// let s = \"x;\n/// ```\nfn f() {}\n");
        assert_eq!(
            found
                .findings
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "crates/txn/src/lib.rs:2: cannot scan this doc example for `unsafe`: a string literal never ends"
            ]
        );
    }

    #[test]
    fn files_belong_to_the_closest_member() {
        let members = [
            "crates/platform".to_owned(),
            "crates/platform/fault".to_owned(),
            "crates/core".to_owned(),
        ];
        assert_eq!(
            owner(&members, "crates/platform/src/lib.rs"),
            Some("crates/platform")
        );
        assert_eq!(
            owner(&members, "crates/platform/fault/src/lib.rs"),
            Some("crates/platform/fault")
        );
        assert_eq!(owner(&members, "crates/coreutil/src/lib.rs"), None);
        assert_eq!(owner(&members, "build.rs"), None);
    }

    #[test]
    fn targets_and_editions() {
        let m = metadata(
            &[
                package("good", "crates/good", None, &[]),
                package_with(
                    "bad",
                    "0.1.0",
                    "crates/bad",
                    "null",
                    "2021",
                    &[
                        target("lib", "crates/bad/src/core.txt", "2024"),
                        target("bin", "crates/other/src/main.rs", "2024"),
                        target("test", "crates/bad/tests/t.rs", "2018"),
                    ],
                    &[],
                ),
            ],
            &["good-id", "bad-id"],
        );
        let messages: Vec<_> = check_targets(&m).iter().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            [
                "crates/bad/Cargo.toml: `bad` is on edition 2021; every crate is on 2024, where unsafe attributes and extern blocks need the `unsafe` keyword",
                "crates/bad/Cargo.toml: the target root `crates/bad/src/core.txt` must be a `.rs` file inside `bad`'s directory, where the source checks read it",
                "crates/bad/Cargo.toml: the target root `crates/other/src/main.rs` must be a `.rs` file inside `bad`'s directory, where the source checks read it",
                "crates/bad/Cargo.toml: the target `crates/bad/tests/t.rs` is on edition 2018; every target is on 2024",
            ]
        );
    }

    #[test]
    fn lints() {
        let ok = "[package]\nname = \"a\"\n\n[lints]\nworkspace = true\n";
        assert_eq!(check_member_lints("a/Cargo.toml", ok), []);
        assert_eq!(
            check_member_lints(
                "a/Cargo.toml",
                "lints = { workspace = true }\n[package]\nname = \"a\"\n"
            ),
            []
        );
        let needs = "a/Cargo.toml: needs `[lints] workspace = true`, so that the workspace's `unsafe_code = \"forbid\"` applies (ADR-0003)";
        let none = "[package]\nname = \"a\"\n";
        assert_eq!(
            check_member_lints("a/Cargo.toml", none)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [needs]
        );
        let own = "[lints.rust]\nunsafe_code = \"allow\"\n";
        let found: Vec<_> = check_member_lints("a/Cargo.toml", own)
            .iter()
            .map(ToString::to_string)
            .collect();
        let only = "a member takes the workspace's lints only (`[lints] workspace = true`), so that `unsafe_code` stays `forbid` (ADR-0003)";
        assert_eq!(
            found,
            [
                format!("a/Cargo.toml:1: {only}"),
                format!("a/Cargo.toml:2: {only}"),
                needs.to_owned()
            ]
        );
        assert_eq!(
            check_member_lints("a/Cargo.toml", "[lints]\nworkspace = false\n")
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [needs]
        );
        for manifest in [
            include_str!("../Cargo.toml"),
            include_str!("../../crates/core/Cargo.toml"),
        ] {
            assert_eq!(check_member_lints("x/Cargo.toml", manifest), []);
        }
    }

    #[test]
    fn the_workspace_forbids_unsafe_code() {
        assert_eq!(
            check_workspace_lints("Cargo.toml", include_str!("../../Cargo.toml")),
            None
        );
        for forbidden in [
            "[workspace.lints.rust]\nunsafe_code = \"forbid\"\n",
            "[workspace.lints.rust]\nunsafe_code = 'forbid'\n",
            "[workspace.lints.rust]\nunsafe_code = { level = \"forbid\", priority = 1 }\n",
            "[workspace.lints.rust.unsafe_code]\nlevel = \"forbid\"\n",
            "workspace.lints.rust.unsafe_code = \"forbid\"\n",
        ] {
            assert_eq!(
                check_workspace_lints("Cargo.toml", forbidden),
                None,
                "{forbidden}"
            );
        }
        for weakened in [
            "[workspace.lints.rust]\nunsafe_code = \"deny\"\n",
            "[workspace.lints.rust]\nunsafe_code = \"warn\"\n",
            "[workspace.lints.rust]\nunsafe_code = { level = \"deny\" }\n",
            "[workspace.lints.rust]\nother = \"forbid\"\n",
            "[workspace.lints.clippy]\nunsafe_code = \"forbid\"\n",
            "[workspace]\n",
        ] {
            assert_eq!(
                check_workspace_lints("Cargo.toml", weakened).map(|f| f.to_string()),
                Some(
                    "Cargo.toml: `[workspace.lints.rust] unsafe_code` must stay `\"forbid\"` (ADR-0003)"
                        .to_owned()
                ),
                "{weakened}"
            );
        }
    }
}
