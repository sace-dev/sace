//! Go adapter E2E (issue #18): the multi-package Go fixture module
//! `adapters/go/testdata/sample-mod/` (two packages, a same-package `_test.go`, unexported
//! cross-file calls, `//go:build` twins, a `//go:embed` directive, raw-string / rune traps) driven
//! through the UNCHANGED `sace-engine` + in-process `sace-sgp` server, plus the hostile inputs in
//! `adapters/go/testdata/hostile/`.
//!
//! Two layers:
//! - **Protocol plumbing (always runs).** [`GoFixtureAdapter`] is a deliberately small, test-only
//!   `LanguageAdapter` for `language = "go"` that understands exactly the fixture's Go subset
//!   (top-level `func` / method / `type` / `var` / `const` splitting, same-package and
//!   module-local cross-package call edges, call arity checks). It is routed through
//!   `RouterAdapter`, so every MCP tool below (`create_container`, `create_symbol`,
//!   `write_symbol`, `rename_symbol`, `commit`, `export_git`, `run_tests`) runs the real
//!   Go-language code paths of the engine without needing a Go toolchain.
//! - **Live Go (runs only when `go` is on PATH).** `go test ./...` / `go vet ./...` on staged
//!   transactions, committed heads and surgical exports, and the real stdio Go adapter sidecar
//!   (`adapters/go`, built with `go build`) when it exists. Without `go` these steps print a
//!   clear `SKIP` line and the protocol assertions above still run.

use crate::authoring_and_tests_e2e::{tree_digest, unique_tmp, workspace_root};
use sace_adapter_stdio::StdioAdapter;
use sace_engine::{
    CompatClass, LanguageAdapter, MemoryStore, ObjectStore, ParsedSymbol, RouterAdapter,
    SoundnessMode, SyntaxError,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolMapEntry, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const FIXTURE_REL: &str = "adapters/go/testdata/sample-mod";
const HOSTILE_REL: &str = "adapters/go/testdata/hostile";
const MODULE: &str = "example.com/samplemod";
const ADD_GO: &str = "pkg/math/add.go";
const INTERNAL_GO: &str = "pkg/math/internal.go";
const ADD_TEST_GO: &str = "pkg/math/add_test.go";
const MAIN_GO: &str = "cmd/app/main.go";
const ADD_ID: &str = "go:pkg/math/add.go::Add";
const SUB_ID: &str = "go:pkg/math/add.go::Sub";
const DESCRIBE_ID: &str = "go:pkg/math/add.go::Describe";
const PUSH_ID: &str = "go:pkg/math/add.go::Accumulator.Push";
const CLAMP_ID: &str = "go:pkg/math/internal.go::clamp";
const CLAMP_DOC_ID: &str = "go:pkg/math/internal.go::clampDoc";
const MAIN_ID: &str = "go:cmd/app/main.go::main";
const TEST_ADD_ID: &str = "go:pkg/math/add_test.go::TestAdd";
const TEST_CLAMP_ID: &str = "go:pkg/math/add_test.go::TestClampSaturates";

// ─────────────────────────────────────────────────────────────────────────────────────────
// Go scanning for the fixture subset (pure, iterative: hostile nesting never recurses)
// ─────────────────────────────────────────────────────────────────────────────────────────

/// A Go syntax error at a 1-based line of the scanned text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct GoErr {
    line: u32,
    message: String,
}

fn go_err(line: usize, message: impl Into<String>) -> GoErr {
    GoErr {
        line: u32::try_from(line).unwrap_or(u32::MAX),
        message: message.into(),
    }
}

/// 1-based line of byte offset `at` in `text`.
fn line_at(text: &str, at: usize) -> usize {
    text.as_bytes()[..at.min(text.len())]
        .split(|&b| b == b'\n')
        .count()
}

/// `src` with every comment and the CONTENT of every string / rune / raw string replaced by
/// spaces (newlines and byte offsets preserved), plus, per line, whether that line starts inside
/// a comment or literal. Structural scans run on this text, so code-like text inside literals
/// (`` `func clamp(...) {` ``, `'}'`, `"{"`) is never seen as code.
fn mask(src: &str) -> Result<(String, Vec<bool>), GoErr> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum St {
        Code,
        Line,
        Block,
        Str,
        Rune,
        Raw,
    }
    fn blank(out: &mut String, c: char) {
        if c == '\n' {
            out.push('\n');
        } else {
            out.extend(std::iter::repeat_n(' ', c.len_utf8()));
        }
    }
    let mut out = String::with_capacity(src.len());
    let mut starts_in_literal = vec![false];
    let mut st = St::Code;
    let mut line = 1usize;
    let mut opened_at = 1usize;
    let mut chars = src.chars().peekable();
    while let Some(c) = chars.next() {
        match st {
            St::Code => match c {
                '/' if chars.peek() == Some(&'/') => {
                    st = St::Line;
                    out.push(' ');
                }
                '/' if chars.peek() == Some(&'*') => {
                    st = St::Block;
                    opened_at = line;
                    out.push(' ');
                    chars.next();
                    out.push(' ');
                }
                '"' | '\'' | '`' => {
                    st = match c {
                        '"' => St::Str,
                        '\'' => St::Rune,
                        _ => St::Raw,
                    };
                    opened_at = line;
                    out.push(c);
                }
                _ => out.push(c),
            },
            St::Line => {
                if c == '\n' {
                    st = St::Code;
                }
                blank(&mut out, c);
            }
            St::Block => {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    out.push_str("  ");
                    st = St::Code;
                } else {
                    blank(&mut out, c);
                }
            }
            St::Str | St::Rune => {
                let quote = if st == St::Str { '"' } else { '\'' };
                if c == '\\' {
                    blank(&mut out, c);
                    match chars.next() {
                        Some('\n') | None => {
                            return Err(go_err(opened_at, "string or rune literal not terminated"));
                        }
                        Some(n) => blank(&mut out, n),
                    }
                } else if c == quote {
                    out.push(c);
                    st = St::Code;
                } else if c == '\n' {
                    return Err(go_err(opened_at, "string or rune literal not terminated"));
                } else {
                    blank(&mut out, c);
                }
            }
            St::Raw => {
                if c == '`' {
                    out.push(c);
                    st = St::Code;
                } else {
                    blank(&mut out, c);
                }
            }
        }
        if c == '\n' {
            line += 1;
            starts_in_literal.push(matches!(st, St::Block | St::Raw));
        }
    }
    match st {
        St::Code | St::Line => Ok((out, starts_in_literal)),
        St::Block => Err(go_err(opened_at, "comment not terminated")),
        St::Str | St::Rune => Err(go_err(opened_at, "string or rune literal not terminated")),
        St::Raw => Err(go_err(opened_at, "raw string literal not terminated")),
    }
}

/// Bracket depth at the START of every line of masked text; errors on a mismatched or unclosed
/// bracket (with the line of the offending / unclosed bracket).
fn line_depths(masked: &str) -> Result<Vec<usize>, GoErr> {
    let mut stack: Vec<(char, usize)> = Vec::new();
    let mut depths = vec![0];
    let mut line = 1usize;
    for c in masked.chars() {
        match c {
            '(' | '[' | '{' => stack.push((c, line)),
            ')' | ']' | '}' => {
                let want = match c {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                match stack.pop() {
                    Some((open, _)) if open == want => {}
                    _ => return Err(go_err(line, format!("syntax error: unexpected {c}"))),
                }
            }
            '\n' => {
                line += 1;
                depths.push(stack.len());
            }
            _ => {}
        }
    }
    match stack.last() {
        Some((open, at)) => Err(go_err(*at, format!("syntax error: unclosed {open}"))),
        None => Ok(depths),
    }
}

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

fn is_ident_continue(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// Leading identifier of `s` (after leading whitespace) and the rest after it.
fn take_ident(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let first = s.chars().next()?;
    if !is_ident_start(first) {
        return None;
    }
    let end = s
        .char_indices()
        .find(|&(_, c)| !is_ident_continue(c))
        .map_or(s.len(), |(i, _)| i);
    Some((&s[..end], &s[end..]))
}

/// Byte offset (into `s`) just past the bracket group opening at `s[open]`.
fn close_of(s: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in s[open..].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + i + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Top-level comma-separated segments of a bracket group's inner text (empty ones dropped,
/// so a trailing comma of a multi-line call is fine).
fn top_level_args(inner: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    for (i, c) in inner.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(&inner[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&inner[start..]);
    out.into_iter().filter(|s| !s.trim().is_empty()).collect()
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

const DECL_KEYWORDS: [&str; 4] = ["func", "type", "var", "const"];

fn is_decl_start(masked_line: &str) -> bool {
    take_ident(masked_line).is_some_and(|(kw, rest)| {
        !masked_line.starts_with(char::is_whitespace)
            && DECL_KEYWORDS.contains(&kw)
            && rest.starts_with([' ', '\t', '('])
    })
}

/// Accepted call arity of a function: exactly `fixed`, or at least `fixed` when variadic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Arity {
    fixed: usize,
    variadic: bool,
}

/// What [`parse_decl`] extracts from ONE top-level declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeclInfo {
    kind: &'static str,
    namespace: String,
    name: String,
    surface: String,
    arity: Option<Arity>,
}

impl DeclInfo {
    fn visibility(&self) -> &'static str {
        if self.name.starts_with(char::is_uppercase) {
            "exported"
        } else {
            "unexported"
        }
    }
}

/// Parse exactly one top-level Go declaration (its attached `//` comments and directives
/// included, e.g. `//go:embed banner.txt` above `var banner string`).
fn parse_decl(text: &str) -> Result<DeclInfo, GoErr> {
    let (masked, in_lit) = mask(text)?;
    let depths = line_depths(&masked)?;
    let mut sig = None;
    let mut off = 0usize;
    for (idx, raw) in masked.split_inclusive('\n').enumerate() {
        let line = raw.trim_end_matches('\n');
        let top = depths[idx] == 0 && !in_lit[idx];
        if top && !line.trim().is_empty() {
            match sig {
                None if is_decl_start(line) => sig = Some(off),
                None => {
                    return Err(go_err(
                        idx + 1,
                        "syntax error: non-declaration statement outside function body",
                    ));
                }
                Some(_) if is_decl_start(line) => {
                    return Err(go_err(idx + 1, "expected exactly one declaration"));
                }
                Some(_) => {}
            }
        }
        off += raw.len();
    }
    let sig = sig.ok_or_else(|| go_err(1, "expected a declaration"))?;
    let decl_line = line_at(text, sig);
    let m = &masked[sig..];
    let (kw, rest) = take_ident(m).ok_or_else(|| go_err(decl_line, "expected a declaration"))?;
    let rest_at = m.len() - rest.len();
    let bad_name = || go_err(decl_line, format!("syntax error: bad `{kw}` name"));
    match kw {
        "func" => {
            let mut at = rest_at + (rest.len() - rest.trim_start().len());
            let mut namespace = String::new();
            if m[at..].starts_with('(') {
                let end = close_of(m, at).ok_or_else(bad_name)?;
                let recv_type = m[at + 1..end - 1]
                    .split_whitespace()
                    .last()
                    .unwrap_or_default()
                    .trim_start_matches('*');
                let recv_type = recv_type.split('[').next().unwrap_or_default();
                namespace = take_ident(recv_type).ok_or_else(bad_name)?.0.to_string();
                at = end;
            }
            let (name, after) = take_ident(&m[at..]).ok_or_else(bad_name)?;
            let mut at = m.len() - after.trim_start().len();
            if m[at..].starts_with('[') {
                at = close_of(m, at).ok_or_else(bad_name)?;
                at += m[at..].len() - m[at..].trim_start().len();
            }
            if !m[at..].starts_with('(') {
                return Err(go_err(decl_line, "syntax error: expected ("));
            }
            let params_end = close_of(m, at).ok_or_else(bad_name)?;
            let params = top_level_args(&m[at + 1..params_end - 1]);
            let variadic = params.last().is_some_and(|p| p.contains("..."));
            let fixed = params.len() - usize::from(variadic);
            // Body opens at the first `{` at bracket depth 0 after the parameters (results like
            // `interface{ M() }` sit inside parens / brackets in this subset).
            let mut depth = 0usize;
            let mut body_at = m.len();
            for (i, c) in m[params_end..].char_indices() {
                match c {
                    '(' | '[' => depth += 1,
                    ')' | ']' => depth = depth.saturating_sub(1),
                    '{' if depth == 0 => {
                        body_at = params_end + i;
                        break;
                    }
                    _ => {}
                }
            }
            if body_at < m.len() {
                let end = close_of(m, body_at).ok_or_else(bad_name)?;
                let trailing = m[end..].trim_start();
                if !trailing.is_empty() {
                    return Err(go_err(
                        line_at(text, m.len() - trailing.len() + sig),
                        "syntax error: unexpected text after function body",
                    ));
                }
            }
            Ok(DeclInfo {
                kind: if namespace.is_empty() {
                    "function"
                } else {
                    "method"
                },
                namespace,
                name: name.to_string(),
                surface: collapse_ws(&text[sig..sig + body_at]),
                arity: Some(Arity { fixed, variadic }),
            })
        }
        "type" | "var" | "const" => {
            let (name, after) = take_ident(rest).ok_or_else(bad_name)?;
            let kind = match kw {
                "var" => "var",
                "const" => "const",
                _ => {
                    let after = after.trim_start();
                    let after = if after.starts_with('[') {
                        let open = m.len() - after.len();
                        close_of(m, open).map_or("", |e| m[e..].trim_start())
                    } else {
                        after
                    };
                    match take_ident(after).map(|(w, _)| w) {
                        Some("struct") => "struct",
                        Some("interface") => "interface",
                        _ => "type",
                    }
                }
            };
            Ok(DeclInfo {
                kind,
                namespace: String::new(),
                name: name.to_string(),
                surface: collapse_ws(&text[sig..]),
                arity: None,
            })
        }
        _ => Err(bad_name()),
    }
}

/// One `.go` file split into its verbatim header (build constraints, package clause, imports)
/// and its top-level declarations.
#[derive(Debug)]
struct GoFile {
    header: Vec<String>,
    decls: Vec<(String, usize, DeclInfo)>,
}

fn parse_go_file(src: &str) -> Result<GoFile, GoErr> {
    let (masked, in_lit) = mask(src)?;
    let depths = line_depths(&masked)?;
    let lines: Vec<&str> = src.lines().collect();
    let mlines: Vec<&str> = masked.lines().collect();
    let top = |i: usize| depths[i] == 0 && !in_lit[i];
    let is_comment = |i: usize| top(i) && lines[i].trim_start().starts_with("//");
    let is_blank = |i: usize| top(i) && lines[i].trim().is_empty();

    // Declaration starts, each pulled up over its directly attached comment lines.
    let mut starts = Vec::new();
    for (i, ml) in mlines.iter().enumerate() {
        if top(i) && is_decl_start(ml) {
            let mut s = i;
            while s > 0 && is_comment(s - 1) {
                s -= 1;
            }
            starts.push(s);
        }
    }
    let header_end = starts.first().copied().unwrap_or(lines.len());
    let mut header: Vec<String> = lines[..header_end]
        .iter()
        .map(ToString::to_string)
        .collect();
    while header.last().is_some_and(|l| l.trim().is_empty()) {
        header.pop();
    }
    let mut saw_package = false;
    for (i, ml) in mlines.iter().enumerate().take(header_end) {
        let word = take_ident(ml).map(|(w, _)| w);
        match word {
            _ if !top(i) || ml.trim().is_empty() || ml.trim() == ")" => {}
            Some("package") if !saw_package => saw_package = true,
            Some("import") if saw_package => {}
            _ => {
                return Err(go_err(
                    i + 1,
                    if saw_package {
                        "syntax error: non-declaration statement outside function body"
                    } else {
                        "expected 'package', found other text"
                    },
                ));
            }
        }
    }
    if !saw_package {
        return Err(go_err(1, "expected 'package', found 'EOF'"));
    }

    let mut decls = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).copied().unwrap_or(lines.len());
        while e > s && is_blank(e - 1) {
            e -= 1;
        }
        // A blank line at depth 0 inside the range ends the declaration: whatever follows is
        // unattached top-level text (e.g. a comment documenting nothing).
        if let Some(gap) = (s..e).find(|&i| is_blank(i)) {
            let stray = (gap..e).find(|&i| !is_blank(i)).unwrap_or(gap);
            return Err(go_err(
                stray + 1,
                "syntax error: unattached top-level text after declaration",
            ));
        }
        let text = lines[s..e].join("\n");
        let info = parse_decl(&text).map_err(|err| GoErr {
            line: err.line + u32::try_from(s).unwrap_or(0),
            message: err.message,
        })?;
        decls.push((text, s + 1, info));
    }
    Ok(GoFile { header, decls })
}

/// Identifier tokens of masked text: `(start, name, qualifier)` where `qualifier` is the
/// identifier before a directly preceding `.` (`math.Add` -> `("Add", Some("math"))`).
fn ident_tokens(masked: &str) -> Vec<(usize, &str, Option<&str>)> {
    let mut out = Vec::new();
    let mut iter = masked.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        if !is_ident_start(c) || masked[..i].ends_with(is_ident_continue) {
            continue;
        }
        let mut end = i + c.len_utf8();
        while let Some(&(j, d)) = iter.peek() {
            if !is_ident_continue(d) {
                break;
            }
            end = j + d.len_utf8();
            iter.next();
        }
        // `x.Name` -> qualifier `x`; `f().Name` -> qualifier `""` (a member of an expression).
        let qualifier = masked[..i].trim_end().strip_suffix('.').map(|b| {
            let b = b.trim_end();
            let start = b
                .char_indices()
                .rev()
                .take_while(|&(_, ch)| is_ident_continue(ch))
                .last()
                .map_or(b.len(), |(k, _)| k);
            &b[start..]
        });
        out.push((i, &masked[i..end], qualifier));
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// The test-only Go fixture adapter
// ─────────────────────────────────────────────────────────────────────────────────────────

/// Test-only `LanguageAdapter` for the fixture's Go subset (see the module docs). Package-level
/// names resolve within the file's directory (= Go package); `alias.Name` resolves through the
/// container's verbatim import lines to module-local packages.
#[derive(Debug, Clone)]
struct GoFixtureAdapter {
    module: String,
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

/// `alias -> Some(module-local package dir)` (or `None` for stdlib / third-party) from
/// verbatim header lines.
fn import_aliases(module: &str, header: &[String]) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    for line in header {
        let Some(q) = line.find('"') else { continue };
        let Some(len) = line[q + 1..].find('"') else {
            continue;
        };
        let path = &line[q + 1..q + 1 + len];
        let explicit = line[..q]
            .split_whitespace()
            .last()
            .filter(|w| *w != "import" && *w != "(");
        let alias = explicit.unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path));
        if alias == "_" || alias == "." {
            continue;
        }
        let local = path
            .strip_prefix(module)
            .and_then(|r| r.strip_prefix('/'))
            .map(ToString::to_string);
        out.insert(alias.to_string(), local);
    }
    out
}

/// Package-level symbols of `dir` named `name` (both `//go:build` twins resolve).
fn package_symbols<'s>(snap: &'s Snapshot, dir: &str, name: &str) -> Vec<&'s SymbolVersion> {
    snap.live_symbols()
        .map(|(_, sv)| sv)
        .filter(|sv| {
            sv.language == "go"
                && sv.namespace.is_empty()
                && sv.display_name == name
                && snap
                    .containers
                    .get(&sv.container_id)
                    .is_some_and(|c| dir_of(&c.path_meta) == dir)
        })
        .collect()
}

fn edge_kind(kind: &str) -> EdgeKind {
    match kind {
        "function" => EdgeKind::Calls,
        "struct" | "interface" | "type" => EdgeKind::TypeRef,
        _ => EdgeKind::References,
    }
}

/// One resolved use of a package-level name inside a symbol body.
struct Use<'s> {
    at: usize,
    shown: String,
    targets: Vec<&'s SymbolVersion>,
    /// `Some(alias)` when written `alias.Name` against a module-local package.
    alias: Option<String>,
}

impl GoFixtureAdapter {
    fn from_go_mod(root: &Path) -> Self {
        let go_mod = fs::read_to_string(root.join("go.mod")).unwrap();
        let module = go_mod
            .lines()
            .find_map(|l| l.strip_prefix("module "))
            .unwrap()
            .trim()
            .to_string();
        Self { module }
    }

    /// Every resolved use of a package-level name in `sv`'s body.
    fn uses<'s>(&self, snap: &'s Snapshot, sv: &SymbolVersion, masked: &str) -> Vec<Use<'s>> {
        let Some(ctr) = snap.containers.get(&sv.container_id) else {
            return Vec::new();
        };
        let dir = dir_of(&ctr.path_meta);
        let aliases = import_aliases(&self.module, &ctr.external_imports);
        let mut out = Vec::new();
        for (at, name, qualifier) in ident_tokens(masked) {
            if let Some(q) = qualifier {
                if let Some(Some(pkg)) = aliases.get(q) {
                    out.push(Use {
                        at,
                        shown: format!("{q}.{name}"),
                        targets: package_symbols(snap, pkg, name),
                        alias: Some(q.to_string()),
                    });
                }
            } else {
                let targets: Vec<_> = package_symbols(snap, dir, name)
                    .into_iter()
                    .filter(|t| t.symbol_id != sv.symbol_id)
                    .collect();
                if !targets.is_empty() {
                    out.push(Use {
                        at,
                        shown: name.to_string(),
                        targets,
                        alias: None,
                    });
                }
            }
        }
        out
    }

    fn check(&self, snap: &Snapshot, sv: &SymbolVersion) -> Vec<Diagnostic> {
        let diag = |line: usize, message: String| Diagnostic {
            symbol_id: sv.symbol_id.clone(),
            line: u32::try_from(line).unwrap_or(u32::MAX),
            message,
            suggestion: None,
        };
        let parsed = parse_decl(&sv.body).and_then(|d| mask(&sv.body).map(|m| (d, m.0)));
        let masked = match parsed {
            Ok((_, masked)) => masked,
            Err(e) => return vec![diag(e.line as usize, e.message)],
        };
        let mut out = Vec::new();
        for u in self.uses(snap, sv, &masked) {
            let line = line_at(&sv.body, u.at);
            let Some(target) = u.targets.first() else {
                out.push(diag(line, format!("undefined: {}", u.shown)));
                continue;
            };
            if u.alias.is_some() && !target.display_name.starts_with(char::is_uppercase) {
                out.push(diag(line, format!("name {} not exported", u.shown)));
                continue;
            }
            let after = u.at + target.display_name.len();
            if !masked[after..].starts_with('(') || target.kind != "function" {
                continue;
            }
            let Some(arity) = parse_decl(&target.body).ok().and_then(|d| d.arity) else {
                continue;
            };
            let Some(close) = close_of(&masked, after) else {
                continue;
            };
            let args = top_level_args(&masked[after + 1..close - 1]);
            if args.last().is_some_and(|a| a.trim_end().ends_with("...")) {
                continue;
            }
            let have = args.len();
            let problem = if have < arity.fixed {
                Some("not enough")
            } else if have > arity.fixed && !arity.variadic {
                Some("too many")
            } else {
                None
            };
            if let Some(p) = problem {
                out.push(diag(
                    line,
                    format!(
                        "{p} arguments in call to {}\n\thave ({have})\n\twant ({})",
                        u.shown, arity.fixed
                    ),
                ));
            }
        }
        out
    }

    fn import_root(&self, root: &Path) -> Result<Snapshot, String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
            let mut entries: Vec<_> = fs::read_dir(dir)
                .map_err(|e| e.to_string())?
                .filter_map(Result::ok)
                .collect();
            entries.sort_by_key(fs::DirEntry::file_name);
            for e in entries {
                let p = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                if p.is_dir() {
                    if name != "testdata" && name != "vendor" && !name.starts_with('.') {
                        walk(root, &p, out)?;
                    }
                } else if p.extension().is_some_and(|x| x == "go") {
                    let rel = p.strip_prefix(root).map_err(|e| e.to_string())?;
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
            Ok(())
        }
        let mut files = Vec::new();
        walk(root, root, &mut files)?;
        let mut symbols = BTreeMap::new();
        let mut containers = BTreeMap::new();
        for rel in &files {
            let src = fs::read_to_string(root.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
            let file =
                parse_go_file(&src).map_err(|e| format!("{rel}:{}: {}", e.line, e.message))?;
            let cid = format!(
                "ctr_go_{}",
                rel.replace(|c: char| !c.is_alphanumeric(), "_")
            );
            let mut ctr = Container::new(cid.clone(), "go", "module", rel.clone(), false);
            ctr.external_imports.clone_from(&file.header);
            for (rank, (body, line, info)) in file.decls.into_iter().enumerate() {
                let sid = new_symbol_id(rel, &info);
                ctr.members.push(sid.clone());
                let mut sv = go_symbol(&sid, &cid, &info, body, (rank as u64 + 1) << 16);
                sv.source_line = u32::try_from(line).ok();
                symbols.insert(sid, sv);
            }
            ctr.rehash();
            containers.insert(cid, ctr);
        }
        let mut snap = Snapshot::from_maps(symbols, containers);
        let ids: Vec<SymbolId> = snap.symbols.keys().cloned().collect();
        for sid in ids {
            let (refs, _) = self.analyze_symbol(&snap, &snap.symbols[&sid])?;
            if let Some(sv) = snap.symbols.get_mut(&sid) {
                sv.refs = refs;
                sv.rehash();
            }
        }
        snap.compute_id();
        Ok(snap)
    }
}

fn new_symbol_id(rel: &str, info: &DeclInfo) -> SymbolId {
    if info.namespace.is_empty() {
        format!("go:{rel}::{}", info.name)
    } else {
        format!("go:{rel}::{}.{}", info.namespace, info.name)
    }
}

fn go_symbol(sid: &str, cid: &str, info: &DeclInfo, body: String, rank: u64) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: sid.to_string(),
        alive: true,
        language: "go".into(),
        kind: info.kind.into(),
        display_name: info.name.clone(),
        namespace: info.namespace.clone(),
        container_id: cid.to_string(),
        parent_id: None,
        visibility: info.visibility().into(),
        body,
        doc: String::new(),
        contract: Contract::new("go", info.surface.clone()),
        refs: BTreeSet::new(),
        order_rank: rank,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    sv
}

impl LanguageAdapter for GoFixtureAdapter {
    fn language(&self) -> &'static str {
        "go"
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }

    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.surface == new.surface {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.refs.iter().any(|e| &e.to == target))
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let diags: Vec<Diagnostic> = to_check
            .iter()
            .filter_map(|id| overlay_snapshot.symbols.get(id))
            .filter(|sv| sv.alive && sv.language == "go")
            .flat_map(|sv| self.check(overlay_snapshot, sv))
            .collect();
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("unknown container `{container_id}`"))?;
        let mut members: Vec<&SymbolVersion> = ctr
            .members
            .iter()
            .filter_map(|m| snapshot.symbols.get(m))
            .filter(|sv| sv.alive)
            .collect();
        members.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
        let mut text = String::new();
        let mut map = Vec::new();
        let entry = |text: &str, start: usize, symbol_id: Option<SymbolId>| SymbolMapEntry {
            start_byte: start,
            end_byte: text.len(),
            symbol_id,
            line_offset: u32::try_from(line_at(text, start) - 1).unwrap_or(0),
        };
        let header = ctr.external_imports.join("\n");
        if !header.is_empty() {
            text.push_str(&header);
            map.push(entry(&text, 0, None));
        }
        for sv in members {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            let start = text.len();
            text.push_str(sv.body.trim_end_matches('\n'));
            map.push(entry(&text, start, Some(sv.symbol_id.clone())));
        }
        text.push('\n');
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let info =
            parse_decl(&symbol.body).map_err(|e| format!("line {}: {}", e.line, e.message))?;
        let (masked, _) = mask(&symbol.body).map_err(|e| e.message)?;
        let refs = self
            .uses(overlay_snapshot, symbol, &masked)
            .into_iter()
            .flat_map(|u| u.targets)
            .map(|t| DependencyEdge {
                to: t.symbol_id.clone(),
                kind: edge_kind(&t.kind),
            })
            .collect();
        Ok((refs, Contract::new("go", info.surface)))
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        Ok(match parse_decl(body) {
            Ok(info) => ParsedSymbol {
                ok: true,
                kind: Some(info.kind.into()),
                namespace: Some(info.namespace.clone()),
                display_name: Some(info.name.clone()),
                visibility: Some(info.visibility().into()),
                contract: Some(Contract::new("go", info.surface)),
                doc: None,
                syntax_error: None,
            },
            Err(e) => ParsedSymbol {
                ok: false,
                syntax_error: Some(SyntaxError {
                    line: e.line,
                    message: e.message,
                }),
                ..ParsedSymbol::default()
            },
        })
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        self.import_root(Path::new(repo_root))
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        Path::new(path)
            .extension()
            .is_some_and(|x| x == "go")
            .then(|| "go".to_string())
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// Harness
// ─────────────────────────────────────────────────────────────────────────────────────────

fn fixture_root() -> PathBuf {
    workspace_root().join(FIXTURE_REL)
}

fn hostile_root() -> PathBuf {
    workspace_root().join(HOSTILE_REL)
}

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let to = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to);
        } else {
            fs::copy(e.path(), &to).unwrap();
        }
    }
}

/// A private copy of the fixture module (`repo_root` of the MCP server; never mutated).
fn fixture_copy(tag: &str) -> PathBuf {
    let dir = unique_tmp(&format!("go_{tag}"));
    let repo = dir.join("sample-mod");
    copy_dir(&fixture_root(), &repo);
    repo
}

/// `go` binary (`SACE_GO` overrides), or `None` with ONE clear skip line per process.
fn go_bin() -> Option<String> {
    static GO: OnceLock<Option<String>> = OnceLock::new();
    GO.get_or_init(|| {
        let bin = std::env::var("SACE_GO").unwrap_or_else(|_| "go".to_string());
        let ok = sace_host::command(&bin)
            .arg("version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!(
                "SKIP(go_adapter_e2e): `{bin}` is not installed on PATH (set SACE_GO to a Go \
                 toolchain); live `go test` / `go vet` / real-adapter steps are skipped, the \
                 Rust/MCP protocol plumbing is still verified"
            );
        }
        ok.then_some(bin)
    })
    .clone()
}

/// Run `go <args>` natively in `dir` (outside SACE) and assert success.
fn go_native_ok(go: &str, dir: &Path, args: &[&str]) {
    let out = sace_host::command(go)
        .args(args)
        .current_dir(dir)
        .env("GOFLAGS", "-mod=mod")
        .env("GOTOOLCHAIN", "local")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "`go {}` failed in {}:\n{}{}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoreKind {
    Memory,
    Sqlite,
}

/// In-process `sace-sgp` server + store + the Go fixture adapter behind the polyglot router.
struct GoMcp {
    server: SgpServer,
    store: Box<dyn ObjectStore>,
    adapter: RouterAdapter,
    repo: PathBuf,
    root: Snapshot,
    root_commit: String,
}

impl GoMcp {
    fn new(tag: &str, kind: StoreKind) -> Self {
        let repo = fixture_copy(tag);
        let go = GoFixtureAdapter::from_go_mod(&repo);
        let root = go.import_repo(repo.to_str().unwrap()).unwrap();
        let store: Box<dyn ObjectStore> = match kind {
            StoreKind::Memory => Box::new(MemoryStore::init_with_root(root.clone(), "main").0),
            StoreKind::Sqlite => {
                let mut s =
                    SqliteStore::open(repo.parent().unwrap().join("go.sace.db"), 16).unwrap();
                s.ensure_root(root.clone(), "main").unwrap();
                Box::new(s)
            }
        };
        let adapter = RouterAdapter::new().with("go", Box::new(go));
        let mut mcp = Self {
            server: SgpServer::new(3, 64).with_repo_root(&repo),
            store,
            adapter,
            repo,
            root,
            root_commit: String::new(),
        };
        mcp.root_commit = mcp.head_commit();
        mcp
    }

    fn call(&mut self, agent: &str, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut *self.store,
            &self.adapter,
            &ToolRequest {
                session_id: agent.to_string(),
                tool: tool.to_string(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(&mut self, agent: &str, tool: &str, params: Value) -> Value {
        let (ok, r) = self.call(agent, tool, params);
        assert!(ok, "`{tool}` ({agent}) failed: {r:#}");
        r
    }

    fn err(&mut self, agent: &str, tool: &str, params: Value) -> Value {
        let (ok, r) = self.call(agent, tool, params);
        assert!(!ok, "`{tool}` ({agent}) unexpectedly succeeded: {r:#}");
        r
    }

    fn begin(&mut self, agent: &str) -> u64 {
        self.ok(agent, "begin_tx", json!({}))["tx_id"]
            .as_u64()
            .unwrap()
    }

    fn write(&mut self, agent: &str, tx: u64, sid: &str, body: &str) -> Value {
        self.ok(
            agent,
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": sid, "body": body }),
        )
    }

    fn head_commit(&self) -> String {
        self.store.get_ref("main").unwrap()
    }

    fn head(&self) -> Snapshot {
        let c = self.store.get_commit(&self.head_commit()).unwrap();
        self.store.get_snapshot(&c.snapshot_id).unwrap()
    }

    fn projected(&self, snap: &Snapshot, path: &str) -> String {
        let ctr = snap
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap_or_else(|| panic!("no container at `{path}`"));
        let proj = self
            .adapter
            .project_container(snap, &ctr.container_id)
            .unwrap();
        proj.files[path].clone()
    }

    /// `go <args>` through MCP `run_tests` (staged tx or committed ref); `None` without `go`.
    fn go_run_tests(&mut self, tx: Option<u64>, args: &[&str]) -> Option<Value> {
        let go = go_bin()?;
        let mut params = json!({
            "command": go,
            "args": args,
            "timeout_ms": 240_000,
            "max_output_bytes": 65_536,
        });
        if let Some(tx) = tx {
            params["tx_id"] = json!(tx);
        }
        Some(self.ok("agent", "run_tests", params))
    }

    fn cleanup(self) {
        let _ = fs::remove_dir_all(self.repo.parent().unwrap());
    }
}

/// A pristine fixture file.
fn original(path: &str) -> String {
    fs::read_to_string(fixture_root().join(path)).unwrap()
}

fn sym<'s>(snap: &'s Snapshot, sid: &str) -> &'s SymbolVersion {
    snap.symbols
        .get(sid)
        .unwrap_or_else(|| panic!("no symbol `{sid}`"))
}

fn has_edge(snap: &Snapshot, from: &str, to: &str, kind: &EdgeKind) -> bool {
    sym(snap, from)
        .refs
        .iter()
        .any(|e| e.to == to && &e.kind == kind)
}

fn all_live(snap: &Snapshot) -> BTreeSet<SymbolId> {
    snap.live_symbols().map(|(id, _)| id.clone()).collect()
}

/// `(symbol_id, line, message)` of a rejected commit's structured diagnostics.
fn commit_diags(rejected: &Value) -> Vec<(String, u64, String)> {
    rejected["diagnostics"]
        .as_array()
        .unwrap_or_else(|| panic!("no structured diagnostics: {rejected:#}"))
        .iter()
        .map(|d| {
            (
                d["symbol_id"].as_str().unwrap().to_string(),
                d["line"].as_u64().unwrap(),
                d["message"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 1. Fixtures + hostile inputs
// ─────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn go_adapter_fixtures_cover_build_tags_embed_tests_and_hostile_inputs() {
    let root = fixture_root();
    let go_mod = fs::read_to_string(root.join("go.mod")).unwrap();
    assert!(
        go_mod.starts_with(&format!("module {MODULE}\n")),
        "{go_mod}"
    );
    for rel in [
        ADD_GO,
        ADD_TEST_GO,
        INTERNAL_GO,
        "pkg/math/generic.go",
        "pkg/math/fast_amd64.go",
        "pkg/math/fast_generic.go",
        MAIN_GO,
        "cmd/app/banner.txt",
    ] {
        assert!(root.join(rel).is_file(), "missing fixture `{rel}`");
    }
    // `//go:build` twins: complementary constraints, same unexported function.
    let amd = fs::read_to_string(root.join("pkg/math/fast_amd64.go")).unwrap();
    let generic = fs::read_to_string(root.join("pkg/math/fast_generic.go")).unwrap();
    assert!(amd.starts_with("//go:build amd64\n") && generic.starts_with("//go:build !amd64\n"));
    assert!(
        amd.contains("func fastAdd(a, b int) int")
            && generic.contains("func fastAdd(a, b int) int")
    );
    // `//go:embed` directive directly above its variable, with the embedded file present.
    let main = fs::read_to_string(root.join(MAIN_GO)).unwrap();
    assert!(
        main.contains("_ \"embed\"") && main.contains("//go:embed banner.txt\nvar banner string")
    );

    // Every hostile input is rejected with a located syntax error: no panic, no partial file.
    let mut hostile: Vec<PathBuf> = fs::read_dir(hostile_root())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "go"))
        .collect();
    hostile.sort();
    assert!(hostile.len() >= 8, "hostile corpus too small: {hostile:?}");
    let adapter = GoFixtureAdapter {
        module: MODULE.into(),
    };
    for path in &hostile {
        let src = fs::read_to_string(path).unwrap();
        let lines = src.lines().count().max(1);
        let err = parse_go_file(&src).expect_err(&format!("{} must be rejected", path.display()));
        assert!(
            (1..=lines).contains(&(err.line as usize)),
            "{}: error line {} outside 1..={lines}: {}",
            path.display(),
            err.line,
            err.message
        );
        // As a `create_symbol` body: refused (ok=false + located syntax error), never a panic.
        // Only a file-level defect (no package clause) is a valid lone declaration.
        let parsed = adapter.parse_symbol(&src).unwrap();
        if path.ends_with("missing_package.go") {
            assert!(parsed.ok && parsed.display_name.as_deref() == Some("NoPackage"));
        } else {
            assert!(!parsed.ok, "{}: parse_symbol accepted it", path.display());
            assert!(parsed.syntax_error.is_some_and(|e| e.line >= 1));
        }
        // As part of a module: the whole import fails closed and names the file.
        let module = unique_tmp("go_hostile");
        fs::write(
            module.join("go.mod"),
            format!("module {MODULE}\n\ngo 1.21\n"),
        )
        .unwrap();
        fs::write(module.join("bad.go"), &src).unwrap();
        let e = adapter.import_repo(module.to_str().unwrap()).unwrap_err();
        assert!(e.starts_with("bad.go:"), "{}: {e}", path.display());
        let _ = fs::remove_dir_all(&module);
    }
    // Pathological nesting is scanned iteratively (no stack overflow) both ways.
    let deep = format!(
        "func F() {{\n\t_ = {}0{}\n}}",
        "(".repeat(50_000),
        ")".repeat(50_000)
    );
    assert_eq!(parse_decl(&deep).unwrap().name, "F");
    let unclosed = format!("func F() {{\n\t_ = {}0\n}}", "(".repeat(50_000));
    assert!(parse_decl(&unclosed).is_err());
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 2. Import: multi-package module, 0 diagnostics, exact round trip
// ─────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn go_adapter_imports_multi_package_module_with_zero_diagnostics() {
    let mcp = GoMcp::new("import", StoreKind::Memory);
    let snap = &mcp.root;
    let paths: BTreeSet<&str> = snap
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            MAIN_GO,
            ADD_GO,
            ADD_TEST_GO,
            "pkg/math/fast_amd64.go",
            "pkg/math/fast_generic.go",
            "pkg/math/generic.go",
            INTERNAL_GO,
        ]),
        "every .go file (and nothing from testdata/) is one container"
    );
    assert!(snap.containers.values().all(|c| c.language == "go"));
    assert_eq!(mcp.adapter.validate_scoped(snap, &all_live(snap)), Ok(()));

    // Kinds, namespaces, visibility.
    assert_eq!(sym(snap, PUSH_ID).kind, "method");
    assert_eq!(sym(snap, PUSH_ID).namespace, "Accumulator");
    assert_eq!(sym(snap, "go:pkg/math/add.go::Accumulator").kind, "struct");
    assert_eq!(
        sym(snap, "go:pkg/math/generic.go::Number").kind,
        "interface"
    );
    assert_eq!(sym(snap, "go:pkg/math/generic.go::Sum").kind, "function");
    assert_eq!(sym(snap, CLAMP_ID).visibility, "unexported");
    assert_eq!(sym(snap, ADD_ID).visibility, "exported");
    assert_eq!(sym(snap, ADD_ID).contract.surface, "func Add(a, b int) int");

    // Edges: cross-package (module import), same-package unexported across files, both
    // `//go:build` twins, receiver types, tests -> code.
    assert!(has_edge(snap, MAIN_ID, ADD_ID, &EdgeKind::Calls));
    assert!(has_edge(snap, MAIN_ID, DESCRIBE_ID, &EdgeKind::Calls));
    assert!(has_edge(snap, ADD_ID, CLAMP_ID, &EdgeKind::Calls));
    assert!(has_edge(
        snap,
        ADD_ID,
        "go:pkg/math/fast_amd64.go::fastAdd",
        &EdgeKind::Calls
    ));
    assert!(has_edge(
        snap,
        ADD_ID,
        "go:pkg/math/fast_generic.go::fastAdd",
        &EdgeKind::Calls
    ));
    assert!(has_edge(
        snap,
        ADD_ID,
        "go:pkg/math/internal.go::MinValue",
        &EdgeKind::References
    ));
    assert!(has_edge(
        snap,
        PUSH_ID,
        "go:pkg/math/add.go::Accumulator",
        &EdgeKind::TypeRef
    ));
    assert!(has_edge(snap, PUSH_ID, ADD_ID, &EdgeKind::Calls));
    assert!(has_edge(snap, TEST_CLAMP_ID, CLAMP_ID, &EdgeKind::Calls));
    assert!(has_edge(snap, TEST_ADD_ID, ADD_ID, &EdgeKind::Calls));
    assert!(has_edge(
        snap,
        "go:pkg/math/generic.go::Sum",
        "go:pkg/math/generic.go::Number",
        &EdgeKind::TypeRef
    ));

    // Raw-string / rune traps: never split, never a source of edges.
    let internal = snap
        .containers
        .values()
        .find(|c| c.path_meta == INTERNAL_GO)
        .unwrap();
    let names: Vec<&str> = internal
        .members
        .iter()
        .map(|m| sym(snap, m).display_name.as_str())
        .collect();
    assert_eq!(
        names,
        ["clampDoc", "MinValue", "MaxValue", "clamp", "braces"]
    );
    assert!(sym(snap, CLAMP_DOC_ID).refs.is_empty());
    assert!(
        sym(snap, CLAMP_DOC_ID)
            .body
            .contains("\nfunc clamp(v, lo, hi int) int {\n}`")
    );
    // Directives ride along with their declaration / header.
    assert!(
        sym(snap, "go:cmd/app/main.go::banner")
            .body
            .starts_with("//go:embed banner.txt\n")
    );
    let fast = snap
        .containers
        .values()
        .find(|c| c.path_meta == "pkg/math/fast_amd64.go")
        .unwrap();
    assert_eq!(
        fast.external_imports,
        ["//go:build amd64", "", "package math"]
    );

    // Exact, byte-for-byte round trip of every file through the router.
    for path in paths {
        assert_eq!(
            mcp.projected(snap, path),
            original(path),
            "round trip of `{path}`"
        );
    }
    assert_eq!(
        mcp.adapter.language_for_path("pkg/math/mul.go").as_deref(),
        Some("go")
    );

    // The same graph is visible through MCP reads.
    let mut mcp = mcp;
    let callers = mcp.ok("agent", "callers", json!({ "symbol_id": CLAMP_ID }));
    let text = callers.to_string();
    for caller in [ADD_ID, SUB_ID, TEST_CLAMP_ID] {
        assert!(
            text.contains(caller),
            "callers of clamp miss `{caller}`: {callers:#}"
        );
    }
    let outline = mcp.ok(
        "agent",
        "read_container",
        json!({ "path": MAIN_GO, "bodies": true }),
    );
    assert!(
        outline.to_string().contains("//go:embed banner.txt"),
        "{outline:#}"
    );
    mcp.cleanup();
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 3. Concurrent agents editing the same .go file
// ─────────────────────────────────────────────────────────────────────────────────────────

const ADD_ALICE: &str = "// Add returns a+b clamped to [MinValue, MaxValue].\nfunc Add(a, b int) int {\n\t// clamp keeps the result inside the package limits (alice: operands swapped).\n\treturn clamp(fastAdd(b, a), MinValue, MaxValue)\n}";

const SUB_BOB: &str = "// Sub returns a-b clamped to [MinValue, MaxValue].\nfunc Sub(a, b int) int {\n\tdiff := a - b // bob: named intermediate\n\treturn clamp(diff, MinValue, MaxValue)\n}";

fn concurrent_same_file_suite(kind: StoreKind) {
    let ctx = format!("[{kind:?}]");
    let mut mcp = GoMcp::new("concurrent", kind);
    let base = mcp.head_commit();
    let alice = mcp.begin("alice");
    let bob = mcp.begin("bob");
    let w = mcp.write("alice", alice, ADD_ID, ADD_ALICE);
    assert_eq!(w["advisory_diagnostics"], json!([]), "{ctx} {w:#}");
    let w = mcp.write("bob", bob, SUB_ID, SUB_BOB);
    assert_eq!(w["advisory_diagnostics"], json!([]), "{ctx} {w:#}");
    let c1 = mcp.ok(
        "alice",
        "commit",
        json!({ "tx_id": alice, "message": "alice: Add" }),
    );
    // bob's tx is now based on a stale HEAD but touches a different function: no conflict,
    // no rebase needed.
    let c2 = mcp.ok(
        "bob",
        "commit",
        json!({ "tx_id": bob, "message": "bob: Sub" }),
    );
    assert_ne!(c1["commit_id"], c2["commit_id"]);
    let head = mcp.head();
    assert_eq!(sym(&head, ADD_ID).body, ADD_ALICE, "{ctx}");
    assert_eq!(sym(&head, SUB_ID).body, SUB_BOB, "{ctx}");
    assert_eq!(
        mcp.adapter.validate_scoped(&head, &all_live(&head)),
        Ok(()),
        "{ctx}"
    );
    let expected = original(ADD_GO)
        .replace(sym(&mcp.root, ADD_ID).body.as_str(), ADD_ALICE)
        .replace(sym(&mcp.root, SUB_ID).body.as_str(), SUB_BOB);
    assert_eq!(
        mcp.projected(&head, ADD_GO),
        expected,
        "{ctx} both edits in one file"
    );
    assert_ne!(mcp.head_commit(), base);

    // Control: two agents writing the SAME function do conflict (the guard is not vacuous).
    let carol = mcp.begin("carol");
    let dave = mcp.begin("dave");
    let describe = sym(&head, DESCRIBE_ID).body.clone();
    mcp.write(
        "carol",
        carol,
        DESCRIBE_ID,
        &describe.replace("%s(%d, %d)", "%s[%d, %d]"),
    );
    mcp.write(
        "dave",
        dave,
        DESCRIBE_ID,
        &describe.replace("%s(%d, %d)", "%s<%d, %d>"),
    );
    mcp.ok("carol", "commit", json!({ "tx_id": carol }));
    let lost = mcp.err("dave", "commit", json!({ "tx_id": dave }));
    assert!(
        lost.to_string().to_lowercase().contains("conflict"),
        "{ctx} same-symbol race must conflict: {lost:#}"
    );
    mcp.ok("dave", "abort", json!({ "tx_id": dave }));

    if let Some(run) = mcp.go_run_tests(None, &["test", "./..."]) {
        assert_eq!(run["passed"], true, "{ctx} go test on HEAD: {run:#}");
    }
    assert_eq!(
        tree_digest(&mcp.repo),
        tree_digest(&fixture_root()),
        "{ctx} repo_root mutated"
    );
    mcp.cleanup();
}

#[test]
fn go_adapter_concurrent_same_file_edits_memory_store() {
    concurrent_same_file_suite(StoreKind::Memory);
}

#[test]
fn go_adapter_concurrent_same_file_edits_sqlite_store() {
    concurrent_same_file_suite(StoreKind::Sqlite);
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 4. Breaking signature change: rejected at the exact caller symbol + line
// ─────────────────────────────────────────────────────────────────────────────────────────

const ADD_3_ARGS: &str = "// Add returns a+b+c clamped to [MinValue, MaxValue].\nfunc Add(a, b, c int) int {\n\treturn clamp(fastAdd(a, b)+c, MinValue, MaxValue)\n}";

#[test]
fn go_adapter_breaking_signature_change_is_rejected_at_exact_caller_lines() {
    let mut mcp = GoMcp::new("breaking", StoreKind::Sqlite);
    let head0 = mcp.head_commit();
    let tx = mcp.begin("agent");
    mcp.write("agent", tx, ADD_ID, ADD_3_ARGS);
    let rejected = mcp.err("agent", "commit", json!({ "tx_id": tx }));
    assert_eq!(rejected["tx_alive"], true, "{rejected:#}");
    let diags: BTreeSet<(String, u64, String)> = commit_diags(&rejected).into_iter().collect();
    let want = |sid: &str, line: u64, callee: &str| {
        (
            sid.to_string(),
            line,
            format!("not enough arguments in call to {callee}\n\thave (2)\n\twant (3)"),
        )
    };
    assert_eq!(
        diags,
        BTreeSet::from([
            // cmd/app/main.go, cross-package: `fmt.Println(..., math.Add(2, 3))` (body line 3).
            want(MAIN_ID, 3, "math.Add"),
            // Same package, method on a struct (line 1 is its doc comment).
            want(PUSH_ID, 3, "Add"),
            // `_test.go`; the `"Add(2, 3) = %d"` string literal on line 3 is NOT a call.
            want(TEST_ADD_ID, 2, "Add"),
        ]),
        "{rejected:#}"
    );
    assert_eq!(
        mcp.head_commit(),
        head0,
        "a rejected commit never moves HEAD"
    );

    // Fix every caller in the SAME tx and the commit goes through.
    let head = mcp.head();
    let fixes = [
        (MAIN_ID, "math.Add(2, 3)", "math.Add(2, 3, 0)"),
        (PUSH_ID, "Add(a.Total, v)", "Add(a.Total, v, 0)"),
        (TEST_ADD_ID, "got := Add(2, 3)", "got := Add(2, 3, 0)"),
    ];
    for (sid, old, new) in fixes {
        let body = sym(&head, sid).body.replacen(old, new, 1);
        let w = mcp.write("agent", tx, sid, &body);
        assert_eq!(w["advisory_diagnostics"], json!([]), "{w:#}");
    }
    if let Some(run) = mcp.go_run_tests(Some(tx), &["vet", "./..."]) {
        assert_eq!(run["passed"], true, "go vet on the staged fix: {run:#}");
    }
    mcp.ok(
        "agent",
        "commit",
        json!({ "tx_id": tx, "message": "Add: third operand" }),
    );
    let head = mcp.head();
    assert_eq!(
        sym(&head, ADD_ID).contract.surface,
        "func Add(a, b, c int) int"
    );
    assert_eq!(mcp.adapter.validate_scoped(&head, &all_live(&head)), Ok(()));
    if let Some(run) = mcp.go_run_tests(None, &["test", "./..."]) {
        assert_eq!(run["passed"], true, "go test on the fixed HEAD: {run:#}");
    }

    // Cross-package misuse of an unexported name / unknown name is rejected too.
    let tx = mcp.begin("agent");
    let main = sym(&head, MAIN_ID).body.clone();
    mcp.write(
        "agent",
        tx,
        MAIN_ID,
        &main.replace(
            "fmt.Print(banner)",
            "fmt.Print(banner, math.clamp(1, 0, 2))",
        ),
    );
    let rejected = mcp.err("agent", "commit", json!({ "tx_id": tx }));
    assert!(
        commit_diags(&rejected)
            .iter()
            .any(|(s, l, m)| s == MAIN_ID && *l == 2 && m == "name math.clamp not exported"),
        "{rejected:#}"
    );
    mcp.ok("agent", "abort", json!({ "tx_id": tx }));
    mcp.cleanup();
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 5. Rename: callers rewritten, comments / string / raw-string literals untouched
// ─────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn go_adapter_rename_rewrites_callers_but_not_literals_or_comments() {
    let mut mcp = GoMcp::new("rename", StoreKind::Memory);
    let tx = mcp.begin("agent");
    let r = mcp.ok(
        "agent",
        "rename_symbol",
        json!({ "tx_id": tx, "symbol_id": CLAMP_ID, "new_name": "clampInt" }),
    );
    assert!(r.to_string().contains("clampInt"), "{r:#}");
    mcp.ok(
        "agent",
        "commit",
        json!({ "tx_id": tx, "message": "rename clamp" }),
    );
    let head = mcp.head();
    let clamp = sym(&head, CLAMP_ID);
    assert_eq!(
        clamp.display_name, "clampInt",
        "symbol id is stable across the rename"
    );
    assert!(
        clamp
            .body
            .contains("\nfunc clampInt(v, lo, hi int) int {\n")
    );
    // Callers in another file of the package and in the `_test.go` file are rewritten...
    let add = &sym(&head, ADD_ID).body;
    assert!(
        add.contains("return clampInt(fastAdd(a, b), MinValue, MaxValue)"),
        "{add}"
    );
    assert!(
        add.contains("// clamp keeps the result"),
        "comment rewritten: {add}"
    );
    assert!(
        sym(&head, SUB_ID)
            .body
            .contains("return clampInt(a-b, MinValue, MaxValue)")
    );
    let t = &sym(&head, TEST_CLAMP_ID).body;
    assert!(
        t.contains("got := clampInt(5000, MinValue, MaxValue)"),
        "{t}"
    );
    assert!(
        t.contains("t.Fatalf(\"clamp = %d, want %d\""),
        "string literal rewritten: {t}"
    );
    // ...while the raw-string trap that LOOKS like `func clamp(...)` is byte-identical.
    assert_eq!(
        sym(&head, CLAMP_DOC_ID).body,
        sym(&mcp.root, CLAMP_DOC_ID).body
    );
    assert!(
        has_edge(&head, ADD_ID, CLAMP_ID, &EdgeKind::Calls),
        "edge survives the rename"
    );
    assert_eq!(mcp.adapter.validate_scoped(&head, &all_live(&head)), Ok(()));
    if let Some(run) = mcp.go_run_tests(None, &["test", "./..."]) {
        assert_eq!(run["passed"], true, "go test after the rename: {run:#}");
    }
    mcp.cleanup();
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 6. Surgical export_git: only changed files, directives preserved, new file banner-free
// ─────────────────────────────────────────────────────────────────────────────────────────

const MUL: &str = "// Mul returns a*b clamped to [MinValue, MaxValue].\nfunc Mul(a, b int) int {\n\treturn clamp(a*b, MinValue, MaxValue)\n}";

#[test]
fn go_adapter_surgical_export_git_writes_only_changed_files() {
    let mut mcp = GoMcp::new("export", StoreKind::Sqlite);
    let tx = mcp.begin("agent");
    mcp.write("agent", tx, SUB_ID, SUB_BOB);
    let ctr = mcp.ok(
        "agent",
        "create_container",
        json!({ "tx_id": tx, "path": "pkg/math/mul.go", "language": "go", "external_imports": ["package math"] }),
    );
    let cid = ctr["container_id"].as_str().unwrap().to_string();
    let created = mcp.ok(
        "agent",
        "create_symbol",
        json!({ "tx_id": tx, "container_id": cid, "body": MUL }),
    );
    assert_eq!(created["display_name"], "Mul", "{created:#}");
    assert_eq!(created["advisory_diagnostics"], json!([]), "{created:#}");
    let mul_id = created["symbol_id"].as_str().unwrap().to_string();
    // A malformed declaration is refused by parse_symbol, staging nothing.
    let bad = mcp.err(
        "agent",
        "create_symbol",
        json!({ "tx_id": tx, "container_id": cid, "body": "func Broken(a int {\n}" }),
    );
    let bad = bad.to_string();
    assert!(
        bad.contains("not one parseable declaration") && bad.contains("unclosed ("),
        "{bad}"
    );
    mcp.ok(
        "agent",
        "commit",
        json!({ "tx_id": tx, "message": "Sub + Mul" }),
    );
    let head = mcp.head();
    assert_eq!(sym(&head, &mul_id).kind, "function");
    assert!(has_edge(&head, &mul_id, CLAMP_ID, &EdgeKind::Calls));

    let out = mcp.repo.parent().unwrap().join("export");
    copy_dir(&fixture_root(), &out);
    let report = mcp.ok(
        "agent",
        "export_git",
        json!({ "out_dir": out.to_str().unwrap(), "surgical": true, "base_ref": mcp.root_commit }),
    );
    let mut written: Vec<&str> = report["files_written"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    written.sort_unstable();
    assert_eq!(written, [ADD_GO, "pkg/math/mul.go"], "{report:#}");
    // add.go: exactly one declaration spliced, everything else byte-identical.
    let add_root = sym(&mcp.root, SUB_ID).body.clone();
    assert_eq!(
        fs::read_to_string(out.join(ADD_GO)).unwrap(),
        original(ADD_GO).replace(&add_root, SUB_BOB)
    );
    let mul_text = fs::read_to_string(out.join("pkg/math/mul.go")).unwrap();
    assert!(
        !mul_text.contains(sace_engine::slice::GENERATED_BANNER_MARKER),
        "{mul_text}"
    );
    assert_eq!(mul_text, format!("package math\n\n{MUL}\n"));
    // Untouched files (build-tagged twins, the embed directive, the embedded asset) unchanged.
    let mut before = tree_digest(&fixture_root());
    let mut after = tree_digest(&out);
    for changed in [ADD_GO, "pkg/math/mul.go"] {
        before.remove(changed);
        after.remove(changed);
    }
    assert_eq!(before, after, "surgical export touched an unchanged file");
    if let Some(go) = go_bin() {
        go_native_ok(&go, &out, &["vet", "./..."]);
        go_native_ok(&go, &out, &["test", "./..."]);
        go_native_ok(&go, &out, &["build", "./..."]);
    }
    mcp.cleanup();
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 7. run_tests: staged Go sources projected into the scratch workspace
// ─────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn go_adapter_run_tests_projects_staged_go_sources() {
    let mut mcp = GoMcp::new("run_tests", StoreKind::Memory);
    let digest0 = tree_digest(&mcp.repo);
    let tx = mcp.begin("agent");
    // A runtime bug that still type-checks: Add is off by one.
    let buggy = sym(&mcp.root, ADD_ID)
        .body
        .replace("fastAdd(a, b), MinValue", "fastAdd(a, b)+1, MinValue");
    let w = mcp.write("agent", tx, ADD_ID, &buggy);
    assert_eq!(w["advisory_diagnostics"], json!([]), "{w:#}");

    // Plumbing (no Go toolchain needed): the staged body, untouched sources, go.mod and the
    // embedded asset are all present in the scratch workspace, which is cleaned up afterwards.
    let probes: [(&str, Vec<&str>); 4] = [
        ("grep", vec!["-qF", "fastAdd(a, b)+1, MinValue", ADD_GO]),
        (
            "grep",
            vec!["-qF", "//go:build amd64", "pkg/math/fast_amd64.go"],
        ),
        ("grep", vec!["-qF", "//go:embed banner.txt", MAIN_GO]),
        (
            "test",
            vec!["-f", "go.mod", "-a", "-f", "cmd/app/banner.txt"],
        ),
    ];
    for (cmd, args) in probes {
        let run = mcp.ok(
            "agent",
            "run_tests",
            json!({ "tx_id": tx, "command": cmd, "args": args }),
        );
        assert_eq!(run["passed"], true, "{cmd} {args:?}: {run:#}");
        assert_eq!(run["tx_id"], json!(tx));
        assert!(
            !Path::new(run["workspace"].as_str().unwrap()).exists(),
            "scratch leaked"
        );
    }
    // The committed ref still has the original body.
    let committed = mcp.ok(
        "agent",
        "run_tests",
        json!({ "command": "grep", "args": ["-qF", "fastAdd(a, b)+1", ADD_GO] }),
    );
    assert_eq!(committed["passed"], false, "{committed:#}");

    match mcp.go_run_tests(Some(tx), &["test", "./..."]) {
        Some(red) => {
            assert_eq!(
                red["passed"], false,
                "buggy staged Add must fail go test: {red:#}"
            );
            assert_eq!(red["timed_out"], false);
            let fixed = sym(&mcp.root, ADD_ID).body.clone();
            mcp.write(
                "agent",
                tx,
                ADD_ID,
                &fixed.replace("fastAdd(a, b)", "fastAdd(b, a)"),
            );
            let green = mcp
                .go_run_tests(Some(tx), &["test", "-run", "^TestAdd$", "./pkg/math"])
                .unwrap();
            assert_eq!(green["passed"], true, "fixed staged Add: {green:#}");
        }
        None => eprintln!(
            "SKIP(go_adapter_run_tests_projects_staged_go_sources): live `go test ./...` on the \
             staged tx skipped (`go` not on PATH); projection plumbing verified above"
        ),
    }
    mcp.ok("agent", "abort", json!({ "tx_id": tx }));
    assert_eq!(tree_digest(&mcp.repo), digest0, "repo_root was mutated");
    mcp.cleanup();
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 8. Hostile bodies through MCP fail closed
// ─────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn go_adapter_hostile_bodies_through_mcp_fail_closed() {
    let mut mcp = GoMcp::new("hostile", StoreKind::Memory);
    let head0 = mcp.head_commit();
    let add = sym(&mcp.root, ADD_ID).body.clone();
    let cases: [(&str, String); 4] = [
        ("unbalanced brace", add.trim_end_matches('}').to_string()),
        ("two declarations", format!("{add}\n\nfunc Extra() {{}}")),
        ("stray top-level text", format!("{add}\nreturn 1")),
        (
            "unclosed params",
            add.replace("func Add(a, b int)", "func Add(a, b int"),
        ),
    ];
    for (what, body) in cases {
        let tx = mcp.begin("agent");
        let (ok, staged) = mcp.call(
            "agent",
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": ADD_ID, "body": body }),
        );
        if ok {
            let rejected = mcp.err("agent", "commit", json!({ "tx_id": tx }));
            assert!(
                commit_diags(&rejected)
                    .iter()
                    .any(|(s, l, _)| s == ADD_ID && *l >= 1),
                "{what}: {rejected:#}"
            );
        } else {
            assert!(staged["error"].is_string(), "{what}: {staged:#}");
        }
        mcp.ok("agent", "abort", json!({ "tx_id": tx }));
        assert_eq!(mcp.head_commit(), head0, "{what}: HEAD moved");
    }
    // An unterminated raw string cannot even be analyzed: refused at stage time.
    let tx = mcp.begin("agent");
    let raw = mcp.err(
        "agent",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": CLAMP_DOC_ID, "body": "var clampDoc = `never closed" }),
    );
    assert!(
        raw.to_string()
            .contains("raw string literal not terminated"),
        "{raw:#}"
    );
    mcp.ok("agent", "abort", json!({ "tx_id": tx }));
    mcp.cleanup();
}

// ─────────────────────────────────────────────────────────────────────────────────────────
// 9. The real stdio Go adapter sidecar (live only)
// ─────────────────────────────────────────────────────────────────────────────────────────

/// Directory (under `adapters/go`, outside `testdata/`) of the sidecar's `package main`.
fn real_adapter_main_dir() -> Option<PathBuf> {
    fn find(dir: &Path) -> Option<PathBuf> {
        let mut entries: Vec<_> = fs::read_dir(dir).ok()?.filter_map(Result::ok).collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        let is_main = entries.iter().any(|e| {
            let p = e.path();
            p.extension().is_some_and(|x| x == "go")
                && !p.to_string_lossy().ends_with("_test.go")
                && fs::read_to_string(&p)
                    .is_ok_and(|s| s.lines().any(|l| l.trim() == "package main"))
        });
        if is_main {
            return Some(dir.to_path_buf());
        }
        entries
            .iter()
            .filter(|e| e.path().is_dir() && e.file_name() != "testdata")
            .find_map(|e| find(&e.path()))
    }
    let root = workspace_root().join("adapters/go");
    root.join("go.mod").is_file().then(|| find(&root)).flatten()
}

#[test]
fn go_adapter_real_sidecar_imports_fixture_when_go_is_installed() {
    let Some(go) = go_bin() else {
        eprintln!(
            "SKIP(go_adapter_real_sidecar_imports_fixture_when_go_is_installed): `go` is not on \
             PATH, the real adapters/go sidecar cannot be built"
        );
        return;
    };
    let bin = if let Ok(bin) = std::env::var("SACE_GO_ADAPTER") {
        PathBuf::from(bin)
    } else {
        let Some(main_dir) = real_adapter_main_dir() else {
            eprintln!(
                "SKIP(go_adapter_real_sidecar_imports_fixture_when_go_is_installed): no \
                     `package main` under adapters/go yet (set SACE_GO_ADAPTER to a built sidecar)"
            );
            return;
        };
        let out_dir = unique_tmp("go_sidecar_bin");
        let bin = out_dir.join("sace-adapter-go");
        let build = sace_host::command(&go)
            .args(["build", "-o", bin.to_str().unwrap(), "."])
            .current_dir(&main_dir)
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "go build of {} failed:\n{}",
            main_dir.display(),
            String::from_utf8_lossy(&build.stderr)
        );
        bin
    };
    let sidecar =
        StdioAdapter::spawn("go", SoundnessMode::StaticSound, bin.to_str().unwrap(), &[]).unwrap();
    let repo = fixture_copy("sidecar");
    let snap = sidecar.import_repo(repo.to_str().unwrap()).unwrap();
    let go_paths: BTreeSet<&str> = snap
        .containers
        .values()
        .filter(|c| c.language == "go")
        .map(|c| c.path_meta.as_str())
        .collect();
    for path in [
        MAIN_GO,
        ADD_GO,
        ADD_TEST_GO,
        INTERNAL_GO,
        "pkg/math/generic.go",
    ] {
        assert!(
            go_paths.contains(path),
            "sidecar import misses `{path}`: {go_paths:?}"
        );
    }
    let live: BTreeSet<SymbolId> = snap
        .live_symbols()
        .filter(|(_, sv)| sv.language == "go")
        .map(|(id, _)| id.clone())
        .collect();
    assert_eq!(
        sidecar.validate_scoped(&snap, &live),
        Ok(()),
        "fixture imports with 0 diagnostics"
    );
    // Hostile inputs never take the sidecar down. As in the fixture-adapter suite, only the
    // file-level defect (no package clause) is a valid lone declaration.
    for e in fs::read_dir(hostile_root()).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "go") {
            let src = fs::read_to_string(&p).unwrap();
            if let Ok(parsed) = sidecar.parse_symbol(&src) {
                if p.ends_with("missing_package.go") {
                    assert!(
                        parsed.ok && parsed.display_name.as_deref() == Some("NoPackage"),
                        "sidecar rejected the lone declaration {}: {parsed:?}",
                        p.display()
                    );
                } else {
                    assert!(!parsed.ok, "sidecar accepted hostile {}", p.display());
                }
            }
        }
    }
    let ok = sidecar.parse_symbol(MUL).unwrap();
    assert!(
        ok.ok && ok.display_name.as_deref() == Some("Mul"),
        "sidecar after hostile input: {ok:?}"
    );
    let _ = fs::remove_dir_all(repo.parent().unwrap());
}
