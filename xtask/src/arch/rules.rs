//! Individual architecture ratchet rule evaluators (Rules A through N).

use std::fs;
use std::path::Path;

use crate::{Result, collect_files, forbidden_tokens, strip_lean_comments_and_strings};

use super::lexer::{
    char_word_positions, is_ident, item_end, match_token, matching_close, out_of_line_mod,
    source_line, string_value, word_positions,
};
use super::{
    ALLOW_BLOCKING_MARK, Finding, LANGUAGE_HEURISTICS, LANGUAGE_IDENTIFIERS,
    PRODUCTION_FILE_MAX_LINES, RustSource,
};

/// Rule A over one file.
pub(crate) fn language_boundary(src: &RustSource) -> Vec<Finding> {
    let mut out = Vec::new();
    for (idx, line) in src.views.strings.lines().enumerate() {
        if src.is_test_line(idx + 1) {
            continue;
        }
        for needle in LANGUAGE_HEURISTICS {
            if line.contains(needle) {
                out.push(Finding::new(
                    idx + 1,
                    needle,
                    format!(
                        "language-specific heuristic \"{needle}\" in the language-agnostic core; \
                         move it behind `LanguageAdapter`"
                    ),
                ));
            }
        }
    }
    for (idx, line) in src.views.code.lines().enumerate() {
        if src.is_test_line(idx + 1) {
            continue;
        }
        for ident in LANGUAGE_IDENTIFIERS {
            if !word_positions(line, ident).is_empty() {
                out.push(Finding::new(
                    idx + 1,
                    ident,
                    format!(
                        "language-specific `{ident}` in the language-agnostic core; handle \
                         whitespace structurally at the adapter / slot boundary"
                    ),
                ));
            }
        }
    }
    out.sort_by_key(|f| f.line);
    out
}

/// Rule B over one file.
pub(crate) fn blocking_sleeps(src: &RustSource) -> Vec<Finding> {
    let code: Vec<char> = src.views.code.chars().collect();
    let comments: Vec<&str> = src.views.comments.lines().collect();
    let mut out = Vec::new();
    for pos in char_word_positions(&code, "thread::sleep") {
        let line = 1 + code[..pos].iter().filter(|&&c| c == '\n').count();
        if src.is_test_line(line) {
            continue;
        }
        let marked = [line, line.saturating_sub(1)]
            .iter()
            .filter(|&&l| l > 0)
            .any(|&l| {
                comments
                    .get(l - 1)
                    .is_some_and(|c| c.contains(ALLOW_BLOCKING_MARK))
            });
        if !(marked && inside_spawn_blocking(&code, pos)) {
            out.push(Finding::new(
                line,
                "thread::sleep",
                format!(
                    "`std::thread::sleep` can block a Tokio worker; move it into a \
                     `spawn_blocking` closure and mark it `// {ALLOW_BLOCKING_MARK}`"
                ),
            ));
        }
    }
    out
}

/// Whether `pos` lies inside the argument list of a `spawn_blocking(...)` call.
fn inside_spawn_blocking(code: &[char], pos: usize) -> bool {
    let mut depth = 0usize;
    for j in (0..pos).rev() {
        match code[j] {
            ')' | ']' | '}' => depth += 1,
            '(' | '[' | '{' if depth > 0 => depth -= 1,
            '(' if ends_with_word(&code[..j], "spawn_blocking") => return true,
            _ => {}
        }
    }
    false
}

/// Whether `code`, ignoring trailing whitespace, ends with the whole word `word`.
fn ends_with_word(code: &[char], word: &str) -> bool {
    let end = code
        .iter()
        .rposition(|c| !c.is_whitespace())
        .map_or(0, |i| i + 1);
    let word: Vec<char> = word.chars().collect();
    end >= word.len()
        && code[end - word.len()..end] == word[..]
        && (end == word.len() || !is_ident(code[end - word.len() - 1]))
}

/// Rule C over one file.
pub(crate) fn global_statics(src: &RustSource) -> Vec<Finding> {
    let code: Vec<char> = src.views.code.chars().collect();
    let mut out = Vec::new();
    for pos in char_word_positions(&code, "static") {
        if pos > 0 && code[pos - 1] == '\'' {
            continue; // `'static` lifetime
        }
        let line = 1 + code[..pos].iter().filter(|&&c| c == '\n').count();
        if src.is_test_line(line) {
            continue;
        }
        let end = code[pos..]
            .iter()
            .position(|&c| c == '=' || c == ';')
            .map_or(code.len(), |i| pos + i);
        let decl: String = code[pos + "static".len()..end].iter().collect();
        if !(decl.contains("OnceLock") || decl.contains("Atomic")) {
            continue;
        }
        let decl = decl.trim_start();
        let decl = decl.strip_prefix("mut ").unwrap_or(decl).trim_start();
        let name: String = decl.chars().take_while(|&c| is_ident(c)).collect();
        out.push(Finding::new(
            line,
            &name,
            format!(
                "process-global mutable static `{name}` (OnceLock / Atomic*) is shared by every \
                 repository, session and scratch slot in the process; keep the state on an owning \
                 struct, or add a reviewed entry to GLOBAL_STATIC_ALLOWLIST in xtask/src/arch.rs"
            ),
        ));
    }
    out
}

/// Rule D uses the same Lean scanner as `cargo xtask check-sorry`.
pub(super) fn lean_soundness_errors(root: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    collect_files(&root.join("proofs"), "lean", &mut files)?;
    let mut errors = Vec::new();
    for file in files {
        let source = fs::read_to_string(&file)
            .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        let path = file.strip_prefix(root).unwrap_or(&file);
        for (line, token) in forbidden_tokens(&strip_lean_comments_and_strings(&source)) {
            errors.push(format!(
                "{}:{line}: [D] forbidden Lean token `{token}`",
                path.display()
            ));
        }
    }
    Ok(errors)
}

/// Rule D: `sim <file> <label> <module> <inv> <samples> <steps> <expected>` with at most one
/// sample of at most one step only evaluates the initial state, so it proves nothing about the
/// state machine.
pub(crate) fn quint_tautologies(script: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut joined = String::new();
    let mut start = 0;
    for (idx, line) in script.lines().enumerate() {
        if joined.is_empty() {
            start = idx + 1;
        }
        if let Some(head) = line.strip_suffix('\\') {
            joined.push_str(head);
            joined.push(' ');
            continue;
        }
        joined.push_str(line);
        let words = shell_words(&joined);
        joined.clear();
        if words.first().map(String::as_str) != Some("sim") || words.len() < 7 {
            continue;
        }
        let at_most_one = |w: &str| w.parse::<u64>().is_ok_and(|n| n <= 1);
        if at_most_one(&words[5]) && at_most_one(&words[6]) {
            out.push(Finding::new(
                start,
                "sim",
                format!(
                    "`sim ... {} {}` (max-samples {}, max-steps {}) only evaluates the initial \
                     state; check the property over the real state machine (tlc or a multi-step \
                     sim) instead",
                    words[5], words[6], words[5], words[6]
                ),
            ));
        }
    }
    out
}

/// Split one shell line into words (single / double quotes, backslash escapes); a `#` that
/// starts a word begins a comment.
pub(super) fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur: Option<String> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '#' if cur.is_none() => break,
            c if c.is_whitespace() => {
                if let Some(w) = cur.take() {
                    words.push(w);
                }
            }
            '\'' => {
                let w = cur.get_or_insert_with(String::new);
                w.extend(chars.by_ref().take_while(|&q| q != '\''));
            }
            '"' => {
                let w = cur.get_or_insert_with(String::new);
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' => w.extend(chars.next()),
                        q => w.push(q),
                    }
                }
            }
            '\\' => cur.get_or_insert_with(String::new).extend(chars.next()),
            c => cur.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(cur);
    words
}

/// Rule E (#313): `crates/sace-sgp/src/sgp.rs` production code must wire deferred staging
/// (`begin_deferred` and `StageMode::Deferred`) so SGP pipelines never regress back to running
/// per-step compiler validation.
pub(crate) fn sgp_deferred_staging(src: &RustSource) -> Vec<Finding> {
    let mut has_begin_deferred = false;
    let mut has_stage_mode_deferred = false;
    for (idx, line) in src.views.code.lines().enumerate() {
        if src.is_test_line(idx + 1) {
            continue;
        }
        if !word_positions(line, "begin_deferred").is_empty() {
            has_begin_deferred = true;
        }
        if line.contains("StageMode::Deferred") {
            has_stage_mode_deferred = true;
        }
    }
    let mut out = Vec::new();
    if !has_begin_deferred {
        out.push(Finding::new(
            1,
            "begin_deferred",
            "SGP staging must call `begin_deferred` in production code so multi-step pipelines \
             never run N sequential compiler validations (#313)"
                .into(),
        ));
    }
    if !has_stage_mode_deferred {
        out.push(Finding::new(
            1,
            "StageMode::Deferred",
            "SGP staging must wire `StageMode::Deferred` in production code (#313)".into(),
        ));
    }
    out
}

/// Read the decimal line cap from the repository's `[policy]` table.
pub(super) fn production_file_line_cap(root: &Path) -> Result<usize> {
    let path = root.join("sace.toml");
    let config = match fs::read_to_string(&path) {
        Ok(config) => config,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PRODUCTION_FILE_MAX_LINES);
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let mut in_policy = false;
    let mut cap = None;
    for (index, line) in config.lines().enumerate() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if let Some(table) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            in_policy = matches!(table.trim(), "policy" | "\"policy\"" | "'policy'");
        } else if in_policy
            && let Some((key, value)) = line.split_once('=')
            && matches!(
                key.trim(),
                "max_container_lines" | "\"max_container_lines\"" | "'max_container_lines'"
            )
        {
            let parsed = value.trim().replace('_', "").parse::<usize>();
            let Ok(lines) = parsed else {
                return Err(format!(
                    "{}:{}: policy.max_container_lines must be a positive integer",
                    path.display(),
                    index + 1
                ));
            };
            if lines == 0 || cap.replace(lines).is_some() {
                return Err(format!(
                    "{}:{}: policy.max_container_lines must be positive and specified only once",
                    path.display(),
                    index + 1
                ));
            }
        }
    }
    Ok(cap.unwrap_or(PRODUCTION_FILE_MAX_LINES))
}

/// Rule F caps production file size. Out-of-line test modules are excluded by the caller.
pub(crate) fn production_file_size(src: &RustSource, cap: usize) -> Vec<Finding> {
    let total = src.views.code.lines().count();
    if total > cap {
        vec![Finding::new(
            cap + 1,
            "max_lines",
            format!(
                "production file has {total} lines (cap: {cap}); split into cohesive submodules or extract out-of-line `#[cfg(test)] mod tests;` (#310)"
            ),
        )]
    } else {
        Vec::new()
    }
}

/// Rule G over one production file: all RAII scratch directories must reuse
/// `sace_host::ScratchDir` instead of re-implementing temp-dir creation / `Drop` cleanup (#310).
pub(crate) fn single_scratch_dir(src: &RustSource) -> Vec<Finding> {
    if src.path == "crates/sace-host/src/scratch.rs" {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (idx, line) in src.views.code.lines().enumerate() {
        let line_no = idx + 1;
        if src.is_test_line(line_no) {
            continue;
        }
        let tokens: Vec<&str> = line
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':')
            .filter(|t| !t.is_empty())
            .collect();
        for win in tokens.windows(4) {
            if win[0] == "impl"
                && (win[1] == "Drop" || win[1].ends_with("::Drop"))
                && win[2] == "for"
                && win[3].starts_with("Scratch")
            {
                out.push(Finding::new(
                    line_no,
                    "impl_drop_scratch",
                    format!(
                        "custom `impl Drop for {}` in production code; reuse `sace_host::ScratchDir` (#310)",
                        win[3]
                    ),
                ));
            }
        }
        for win in tokens.windows(2) {
            if win[0] == "struct"
                && matches!(win[1], "ScratchDir" | "ScratchDirectory")
                && !line.contains("sace_host::ScratchDir")
            {
                out.push(Finding::new(
                    line_no,
                    "struct_scratch_dir",
                    format!(
                        "ad-hoc `struct {}` in production code; reuse `sace_host::ScratchDir` (#310)",
                        win[1]
                    ),
                ));
            }
        }
    }
    out
}

/// Rule H over one production file: all outbound TLS `ClientConfig` builders and Hyper HTTP/1.1
/// handshakes must live inside `crates/sace-server/src/http_client.rs` (#310).
pub(crate) fn single_http_client(src: &RustSource) -> Vec<Finding> {
    if src.path == "crates/sace-server/src/http_client.rs" {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (idx, line) in src.views.code.lines().enumerate() {
        let line_no = idx + 1;
        if src.is_test_line(line_no) {
            continue;
        }
        if line.contains("ClientConfig::builder") {
            out.push(Finding::new(
                line_no,
                "ClientConfig::builder",
                "ad-hoc `rustls::ClientConfig::builder*` outside `sace_server::http_client`;                  route outbound TLS through `crates/sace-server/src/http_client.rs` (#310)"
                    .into(),
            ));
        }
        if line.contains("http1::handshake") {
            out.push(Finding::new(
                line_no,
                "http1::handshake",
                "ad-hoc `hyper::client::conn::http1::handshake` outside `sace_server::http_client`;                  use `sace_server::http_client::handshake_http1` (#310)"
                    .into(),
            ));
        }
    }
    out
}

/// Windows Store aliases can intercept "python3"; resolve Python through sace-host.
pub(super) fn hardcoded_python(src: &RustSource) -> Vec<Finding> {
    if src.path.starts_with("crates/sace-host/") || !src.views.strings.contains("python3") {
        return Vec::new();
    }
    let methods = ["command", "program_command", "resolve_program"];
    command_calls(src, "sace_host", &methods, &["python3"])
        .into_iter()
        .filter(|&(line, _, _)| !src.is_test_line(line))
        .map(|(line, _, name)| {
            Finding::new(
                line,
                name,
                "use sace_host::resolve_python or python_command".into(),
            )
        })
        .collect()
}

/// REST handlers must go through the repository's validated path boundary.
pub(super) fn raw_rest_canonicalize(src: &RustSource) -> Vec<Finding> {
    if src.path != "crates/sace-server/src/rest.rs"
        && !src.path.starts_with("crates/sace-server/src/rest/")
    {
        return Vec::new();
    }
    let code: Vec<char> = src.views.code.chars().collect();
    let allowed_fn_range = find_fn_body_char_range(&code, "canonical_repo_root");
    let mut findings = Vec::new();
    for pos in char_word_positions(&code, "canonicalize") {
        let mut before = code[..pos]
            .iter()
            .rev()
            .copied()
            .skip_while(|c| c.is_whitespace());
        let qualified = match before.next() {
            Some('.') => true,
            Some(':') => before.next() == Some(':'),
            _ => false,
        };
        if qualified && match_token(&code, pos + "canonicalize".len(), "(").is_some() {
            let line = source_line(&code, pos);
            if !src.is_test_line(line) {
                findings.push(Finding::new(
                    line,
                    "canonicalize",
                    "use the validated REST path boundary instead of raw canonicalize".into(),
                ));
            }
        }
    }
    for pos in char_word_positions(&code, "canonical_plain") {
        if allowed_fn_range
            .as_ref()
            .is_some_and(|range| range.contains(&pos))
        {
            continue;
        }
        if match_token(&code, pos + "canonical_plain".len(), "(").is_some() {
            let line = source_line(&code, pos);
            if !src.is_test_line(line) {
                findings.push(Finding::new(
                    line,
                    "canonical_plain",
                    "use canonical_repo_root (with validate_lexical_path) instead of raw canonical_plain in REST handlers".into(),
                ));
            }
        }
    }
    findings.sort_by_key(|f| f.line);
    findings
}

fn find_fn_body_char_range(code: &[char], fn_name: &str) -> Option<std::ops::Range<usize>> {
    for pos in char_word_positions(code, fn_name) {
        let before = code[..pos]
            .iter()
            .rev()
            .copied()
            .skip_while(|c| c.is_whitespace())
            .take(2)
            .collect::<Vec<_>>();
        if before != ['n', 'f'] {
            continue;
        }
        let open = code[pos + fn_name.len()..]
            .iter()
            .position(|&c| c == '{')
            .map(|offset| pos + fn_name.len() + offset)?;
        let mut depth = 0usize;
        for (offset, &ch) in code[open..].iter().enumerate() {
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(open..(open + offset + 1));
                }
            }
        }
    }
    None
}

/// This rule also applies inside test-only modules and integration tests.
pub(super) fn unix_test_commands(src: &RustSource) -> Vec<Finding> {
    let calls = command_calls(src, "TestRunSpec", &["new"], &["sh", "sleep", "cat", "env"]);
    if calls.is_empty() {
        return Vec::new();
    }
    let (scopes, _) = unix_scope(&src.views.code);
    calls
        .into_iter()
        .filter(|&(_, pos, _)| !scopes.iter().any(|scope| scope.contains(&pos)))
        .map(|(line, _, name)| {
            Finding::new(
                line,
                name,
                format!("Unix-only {name} in TestRunSpec; use a portable command or #[cfg(unix)]"),
            )
        })
        .collect()
}

/// Match direct string literals without treating Rust comments or strings as executable code.
fn command_calls<'a>(
    src: &RustSource,
    qualifier: &str,
    methods: &[&str],
    commands: &[&'a str],
) -> Vec<(usize, usize, &'a str)> {
    if !src.views.code.contains(qualifier) {
        return Vec::new();
    }
    let code: Vec<char> = src.views.code.chars().collect();
    let strings: Vec<char> = src.views.strings.chars().collect();
    let mut calls = Vec::new();
    for pos in char_word_positions(&code, qualifier) {
        let Some(method) = match_token(&code, pos + qualifier.len(), "::") else {
            continue;
        };
        let Some(arg) = methods
            .iter()
            .find_map(|name| match_token(&code, match_token(&code, method, name)?, "("))
        else {
            continue;
        };
        let first_arg: String = code[arg..]
            .iter()
            .zip(&strings[arg..])
            .take_while(|&(&code, _)| code != ',' && code != ')')
            .map(|(&code, &literal)| if literal == '\0' { code } else { literal })
            .collect();
        if let Some(name) = commands
            .iter()
            .copied()
            .find(|&name| string_value(first_arg.trim()) == Some(name))
        {
            calls.push((source_line(&code, pos), pos, name));
        }
    }
    calls
}

/// Track character ranges so a Unix-gated item cannot exempt its same-line sibling.
pub(super) fn unix_scope(code: &str) -> (Vec<std::ops::Range<usize>>, Vec<String>) {
    let code: Vec<char> = code.chars().collect();
    let mut scopes = Vec::new();
    let mut modules = Vec::new();
    let mut braces = Vec::new();
    let mut pos = 0;
    while pos < code.len() {
        match code[pos] {
            '{' => braces.push(pos),
            '}' => {
                braces.pop();
            }
            '#' => {
                let inner = code.get(pos + 1) == Some(&'!');
                let open = pos + if inner { 2 } else { 1 };
                if code.get(open) != Some(&'[') {
                    pos += 1;
                    continue;
                }
                let end = matching_close(&code, open);
                let attr: String = code[open..end]
                    .iter()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                if unix_cfg(&attr) {
                    let scope_end = if inner {
                        braces
                            .last()
                            .map_or(code.len(), |&brace| matching_close(&code, brace))
                    } else {
                        let scope_end = item_end(&code, end);
                        if braces.is_empty() {
                            let item: String = code[end..scope_end].iter().collect();
                            modules.extend(out_of_line_mod(&item));
                        }
                        scope_end
                    };
                    scopes.push(pos..scope_end);
                }
                pos = end;
                continue;
            }
            _ => {}
        }
        pos += 1;
    }
    (scopes, modules)
}

/// A direct Unix predicate in all(...) is sufficient. A predicate under any(...) is not.
fn unix_cfg(attr: &str) -> bool {
    if attr == "[cfg(unix)]" {
        return true;
    }
    let Some(args) = attr
        .strip_prefix("[cfg(all(")
        .and_then(|s| s.strip_suffix("))]"))
    else {
        return false;
    };
    let mut depth = 0usize;
    let mut start = 0;
    for (pos, ch) in args.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if &args[start..pos] == "unix" {
                    return true;
                }
                start = pos + 1;
            }
            _ => {}
        }
    }
    &args[start..] == "unix"
}

/// Find whole-snapshot symbol scans in adapter `for` bodies. The iterator expression
/// itself may scan live symbols once. Comments and strings have already been masked.
pub(super) fn nested_live_symbol_scans(src: &RustSource) -> Vec<Finding> {
    let chars: Vec<char> = src.views.code.chars().collect();
    let mut loop_bodies = Vec::new();
    for start in char_word_positions(&chars, "for") {
        let after_for = start + "for".len();
        let Some(body) = for_loop_body(&chars, after_for) else {
            continue;
        };
        loop_bodies.push(body..matching_close(&chars, body));
    }

    let mut findings = Vec::new();
    for call in char_word_positions(&chars, "live_symbols") {
        if !loop_bodies.iter().any(|body| body.contains(&call)) {
            continue;
        }
        let receiver = chars[..call].iter().rfind(|c| !c.is_whitespace());
        let arguments = chars[call + "live_symbols".len()..]
            .iter()
            .find(|c| !c.is_whitespace());
        let line = 1 + chars[..call].iter().filter(|&&c| c == '\n').count();
        if receiver == Some(&'.') && arguments == Some(&'(') && !src.is_test_line(line) {
            findings.push(Finding::new(
                line,
                "live_symbols",
                "index the live symbols before the loop or look up container members directly"
                    .into(),
            ));
        }
    }
    findings
}

fn for_loop_body(chars: &[char], mut cursor: usize) -> Option<usize> {
    let mut found_in = false;
    while let Some(&ch) = chars.get(cursor) {
        match ch {
            '(' | '[' => {
                cursor = matching_close(chars, cursor);
                continue;
            }
            '{' => return found_in.then_some(cursor),
            '<' if !found_in => return None,
            ';' | '}' | ')' | ']' => return None,
            'i' if chars.get(cursor + 1) == Some(&'n')
                && !is_ident(chars[cursor - 1])
                && chars.get(cursor + 2).is_none_or(|&next| !is_ident(next)) =>
            {
                found_in = true;
            }
            _ => {}
        }
        cursor += 1;
    }
    None
}

/// Core crate names permitted under `crates/` outside `sace-adapter-*` and `sace-store-*`.
const CORE_CRATE_NAMES: [&str; 7] = [
    "sace-model",
    "sace-engine",
    "sace-sgp",
    "sace-server",
    "sace-git",
    "sace-host",
    "sace-sim",
];

fn is_valid_crate_slug(slug: &str) -> bool {
    !slug.is_empty()
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_valid_workspace_crate_name(name: &str) -> bool {
    CORE_CRATE_NAMES.contains(&name)
        || name
            .strip_prefix("sace-adapter-")
            .is_some_and(is_valid_crate_slug)
        || name
            .strip_prefix("sace-store-")
            .is_some_and(is_valid_crate_slug)
}

fn package_name_from_manifest(toml: &str) -> Option<String> {
    let mut in_package = false;
    for line in toml.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if let Some(table) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_package = table.trim() == "package";
        } else if in_package
            && let Some((key, value)) = line.split_once('=')
            && key.trim() == "name"
        {
            let name = value.trim().strip_prefix('"')?.strip_suffix('"')?;
            return Some(name.to_string());
        }
    }
    None
}

/// Rule M: every crate directory under `crates/` must follow the registered workspace crate
/// taxonomy (`CORE_CRATE_NAMES`, `sace-adapter-*`, `sace-store-*`) and match its `Cargo.toml`
/// `[package] name`.
pub(super) fn workspace_crate_taxonomy(root: &Path) -> Result<Vec<String>> {
    let crates = root.join("crates");
    let entries =
        fs::read_dir(&crates).map_err(|e| format!("cannot read {}: {e}", crates.display()))?;
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|name| crates.join(name).join("Cargo.toml").is_file())
        .collect();
    names.sort();
    let mut errors = Vec::new();
    for dir_name in names {
        if !is_valid_workspace_crate_name(&dir_name) {
            errors.push(format!(
                "crates/{dir_name}/Cargo.toml:1: [M] crate `{dir_name}` is outside the registered \
                 taxonomy (core: {}, `sace-adapter-*`, `sace-store-*`); rename or register it in \
                 xtask/src/arch/rules.rs",
                CORE_CRATE_NAMES.join(", ")
            ));
        }
        let manifest_path = crates.join(&dir_name).join("Cargo.toml");
        let manifest = fs::read_to_string(&manifest_path)
            .map_err(|e| format!("cannot read {}: {e}", manifest_path.display()))?;
        match package_name_from_manifest(&manifest) {
            Some(pkg) if pkg == dir_name => {}
            Some(pkg) => errors.push(format!(
                "crates/{dir_name}/Cargo.toml:1: [M] package name `{pkg}` does not match \
                 directory `crates/{dir_name}`"
            )),
            None => errors.push(format!(
                "crates/{dir_name}/Cargo.toml:1: [M] missing `[package] name`"
            )),
        }
    }
    Ok(errors)
}

/// Rule N (#359): enforce test-cache sidecar encapsulation and `sace-engine` purity.
///
/// - No production code outside `crates/sace-store-sqlite/` may embed `.test-cache.db` directly;
///   sidecar paths must come from `sace_store_sqlite::sidecar_path_for` / `TestCacheStore`.
/// - No production code in `crates/sace-engine/` may reference `SACE_TEST_CACHE_*` env vars;
///   host/storage layers read env vars and pass `TestCacheConfig` in.
pub(super) fn test_cache_boundary(src: &RustSource) -> Vec<Finding> {
    let check_sidecar = !src.path.starts_with("crates/sace-store-sqlite/")
        && src.views.strings.contains(".test-cache.db");
    let check_env = src.path.starts_with("crates/sace-engine/")
        && src.views.strings.contains("SACE_TEST_CACHE_");
    if !check_sidecar && !check_env {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (idx, line) in src.views.strings.lines().enumerate() {
        let line_no = idx + 1;
        if src.is_test_line(line_no) {
            continue;
        }
        if check_sidecar && line.contains(".test-cache.db") {
            out.push(Finding::new(
                line_no,
                ".test-cache.db",
                "direct `.test-cache.db` path outside `sace-store-sqlite`; use \
                 `sace_store_sqlite::sidecar_path_for` or `TestCacheStore` (#359)"
                    .into(),
            ));
        }
        if check_env && line.contains("SACE_TEST_CACHE_") {
            out.push(Finding::new(
                line_no,
                "SACE_TEST_CACHE_",
                "`SACE_TEST_CACHE_*` env var reference in `sace-engine`; keep `sace-engine` pure \
                 and pass `TestCacheConfig` from `sace-store-sqlite` / host layer (#359)"
                    .into(),
            ));
        }
    }
    out
}

/// Rule O (#373): adapter wrappers must forward `ValidationHints` exhaustively instead of
/// falling back to `..ValidationHints::default()` (or `..Default::default()`), so adding any
/// future field forces explicit handling at compile time.
pub(super) fn validation_hints_default_spread(src: &RustSource) -> Vec<Finding> {
    fn is_wrapper_path(path: &str) -> bool {
        path.starts_with("crates/sace-adapter-")
            || path.starts_with("crates/sace-engine/src/router/")
            || path == "crates/sace-engine/src/router.rs"
            || path == "crates/sace-server/src/hot_swap.rs"
            || path.starts_with("crates/sace-server/src/hot_swap/")
    }

    fn is_struct_update_base(code: &[char], mut cursor: usize) -> bool {
        loop {
            while cursor > 0 && code[cursor - 1].is_whitespace() {
                cursor -= 1;
            }
            if cursor >= 2 && code[cursor - 2] == '.' && code[cursor - 1] == '.' {
                return true;
            }
            if cursor >= 2 && code[cursor - 2] == ':' && code[cursor - 1] == ':' {
                cursor -= 2;
                while cursor > 0 && code[cursor - 1].is_whitespace() {
                    cursor -= 1;
                }
                while cursor > 0 && is_ident(code[cursor - 1]) {
                    cursor -= 1;
                }
                continue;
            }
            return false;
        }
    }

    fn is_default_call(code: &[char], after_ident: usize) -> bool {
        let Some(after_colons) = match_token(code, after_ident, "::") else {
            return false;
        };
        let Some(after_default) = match_token(code, after_colons, "default") else {
            return false;
        };
        let Some(after_lparen) = match_token(code, after_default, "(") else {
            return false;
        };
        match_token(code, after_lparen, ")").is_some()
    }

    if !is_wrapper_path(&src.path) {
        return Vec::new();
    }
    let code: Vec<char> = src.views.code.chars().collect();
    let mut findings = Vec::new();
    for pos in char_word_positions(&code, "ValidationHints") {
        let after_ty = pos + "ValidationHints".len();
        if is_default_call(&code, after_ty) && is_struct_update_base(&code, pos) {
            let line = source_line(&code, pos);
            if !src.is_test_line(line) {
                findings.push(Finding::new(
                    line,
                    "..ValidationHints::default()",
                    "`..ValidationHints::default()` silently drops future hint fields; destructure `ValidationHints` exhaustively and forward every field (#373)"
                        .into(),
                ));
            }
            continue;
        }
        if let Some(after_lbrace) = match_token(&code, after_ty, "{") {
            let open = after_lbrace - 1;
            let close = matching_close(&code, open);
            for rel_pos in char_word_positions(&code[open..close], "Default") {
                let abs_pos = open + rel_pos;
                let depth = code[open + 1..abs_pos]
                    .iter()
                    .fold(0usize, |d, &c| match c {
                        '{' => d + 1,
                        '}' => d.saturating_sub(1),
                        _ => d,
                    });
                if depth == 0
                    && is_default_call(&code, abs_pos + "Default".len())
                    && is_struct_update_base(&code, abs_pos)
                {
                    let line = source_line(&code, abs_pos);
                    if !src.is_test_line(line) {
                        findings.push(Finding::new(
                            line,
                            "..ValidationHints::default()",
                            "`..Default::default()` on `ValidationHints` silently drops future hint fields; destructure `ValidationHints` exhaustively and forward every field (#373)"
                                .into(),
                        ));
                    }
                }
            }
        }
    }
    findings.sort_by_key(|f| f.line);
    findings
}
