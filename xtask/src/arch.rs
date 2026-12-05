//! `cargo xtask check-architecture`: deterministic static checks for the repository's hard
//! boundaries (`AGENTS.md` §3, `REVIEW.md`). Each rule is a ratchet: a bug class found in review
//! becomes a rule here so it cannot come back.
//!
//! - **A, language-agnostic core:** no language-specific syntax heuristics (`"import ."`,
//!   `"src/lib.rs"`, `"macro_rules!"`, `"#[proc_macro"` string literals, `squeeze_blank_lines`) in
//!   `sace-engine` / `sace-mcp` production code.
//! - **B, async hygiene:** no `std::thread::sleep` in `sace-server/src/sgp_http.rs` unless it sits
//!   inside a `spawn_blocking(...)` call and carries a `// sace-arch:allow-blocking` comment.
//! - **C, no unchecked process-global state:** every `static` holding a `OnceLock` or an `Atomic*`
//!   in `sace-adapter-*` / `sace-mcp` must be listed in [`GLOBAL_STATIC_ALLOWLIST`].
//! - **D, proof honesty:** `models/check.sh` has no 1-sample, 1-step `sim ... 1 1` check, which
//!   only evaluates the initial state. Lean proofs under `proofs/SACE/` contain no proof holes
//!   or custom axioms.
//! - **E, deferred SGP staging (#313):** `sace-mcp/src/sgp.rs` keeps deferred multi-step staging.
//! - **F, production file-size cap (#310):** production `.rs` files under `crates/*/src` stay at
//!   or below `sace.toml`'s `policy.max_container_lines` (default 2,500), with a shrinking
//!   allowlist for legacy files.
//! - **G, single `ScratchDir` (#310):** no custom `ScratchDir`/`ScratchDirectory` or
//!   `impl Drop for Scratch*` in production code outside `crates/sace-host/src/scratch.rs`.
//! - **H, single `http_client` (#310):** no ad-hoc `ClientConfig::builder*` or `http1::handshake`
//!   in production code outside `crates/sace-server/src/http_client.rs`.
//! - **L, indexed adapter overlays (#327):** adapter loops can look up container members
//!   through the shared index without rescanning every live symbol for each iteration.
//!
//! Test code is exempt: `#[cfg(test)]` / `#[cfg(all(test, ...))]` items and the files of
//! out-of-line `#[cfg(test)] mod x;` modules. An allowlist entry that no longer matches anything
//! is an error, so the lists only shrink.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{Result, collect_files, forbidden_tokens, strip_lean_comments_and_strings};

/// A documented exception: `(repo-relative path, matched key, why it is allowed)`.
type Allow = (&'static str, &'static str, &'static str);

/// Rule A string-literal needles: syntax of one specific language baked into the core.
const LANGUAGE_HEURISTICS: [&str; 4] = ["import .", "src/lib.rs", "macro_rules!", "#[proc_macro"];

/// Rule A identifiers: language-specific helpers that must live behind `LanguageAdapter`.
const LANGUAGE_IDENTIFIERS: [&str; 1] = ["squeeze_blank_lines"];

/// Rule A exceptions, keyed by needle. Pre-existing heuristics that predate the rule, each
/// tracked debt to move behind `LanguageAdapter`; do not add new ones.
const LANGUAGE_HEURISTIC_ALLOWLIST: &[Allow] = &[];

/// Rule C exceptions, keyed by static name: per-process counters and process-lifetime facts
/// whose value is the same for every repository, session and scratch slot in the process.
const GLOBAL_STATIC_ALLOWLIST: &[Allow] = &[
    (
        "crates/sace-adapter-rs/src/lib.rs",
        "WRAPPER_CAPABLE",
        "whether this executable answers the RUSTC_WRAPPER protocol (a fact about the binary)",
    ),
    (
        "crates/sace-adapter-rs/src/lifecycle.rs",
        "STDIN_CLOSED",
        "the sidecar process's own stdin reached EOF",
    ),
    (
        "crates/sace-adapter-rs/src/lifecycle.rs",
        "BUSY",
        "the single-request sidecar process is handling a request (idle watchdog)",
    ),
    (
        "crates/sace-adapter-stdio/src/lib.rs",
        "START",
        "process-start epoch for relative last-use timestamps (immutable once set)",
    ),
    (
        "crates/sace-mcp/src/affected_tests.rs",
        "TEMP_ID",
        "monotonic counter for unique temporary file names",
    ),
    (
        "crates/sace-mcp/src/runtime_trace.rs",
        "NEXT_SESSION",
        "monotonic trace session id",
    ),
    (
        "crates/sace-mcp/src/test_runner.rs",
        "NEXT_RUN",
        "monotonic test run id",
    ),
    (
        "crates/sace-mcp/src/test_runner.rs",
        "SCRATCH_ROOT_OVERRIDE",
        "immutable process-wide --scratch-root set once at server startup",
    ),
    (
        "crates/sace-mcp/src/test_runner.rs",
        "SHORT_ROOT",
        "immutable once-probed Windows per-user short scratch root for this process",
    ),
];

/// Comment that marks a reviewed blocking sleep inside a `spawn_blocking` closure (rule B).
const ALLOW_BLOCKING_MARK: &str = "sace-arch:allow-blocking";

/// Rule F fallback when `sace.toml` does not set `policy.max_container_lines`.
pub(crate) const PRODUCTION_FILE_MAX_LINES: usize = 2_500;

/// Rule F shrinking allowlist for pre-existing production files above [`PRODUCTION_FILE_MAX_LINES`].
/// Never add new entries here; split oversized modules instead (Issue #310).
const LARGE_FILE_ALLOWLIST: &[Allow] = &[
    (
        "crates/sace-engine/src/commit.rs",
        "max_lines",
        "legacy pre-#310 oversized file; split when next touched",
    ),
    (
        "crates/sace-engine/src/cross_lang.rs",
        "max_lines",
        "legacy pre-#310 oversized file; split when next touched",
    ),
    (
        "crates/sace-engine/src/merge.rs",
        "max_lines",
        "legacy pre-#310 oversized file; split when next touched",
    ),
    (
        "crates/sace-engine/src/slice.rs",
        "max_lines",
        "legacy pre-#310 oversized file; split when next touched",
    ),
    (
        "crates/sace-mcp/src/deps.rs",
        "max_lines",
        "legacy pre-#310 oversized file; split when next touched",
    ),
    (
        "crates/sace-mcp/src/lib.rs",
        "max_lines",
        "legacy pre-#310 oversized file; split when next touched",
    ),
    (
        "crates/sace-mcp/src/runner_impact.rs",
        "max_lines",
        "legacy pre-#310 oversized file; split when next touched",
    ),
    (
        "crates/sace-mcp/src/sgp.rs",
        "max_lines",
        "legacy pre-#310 oversized file; split when next touched",
    ),
];

/// One rule violation inside a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Finding {
    /// 1-based line.
    pub(crate) line: usize,
    /// The matched needle or static name: the allowlist key.
    pub(crate) key: String,
    pub(crate) message: String,
}

impl Finding {
    fn new(line: usize, key: &str, message: String) -> Self {
        Self {
            line,
            key: key.to_string(),
            message,
        }
    }
}

/// Run every rule over the repository at `root`; returns the number of files scanned.
pub(crate) fn check_architecture(root: &Path) -> Result<usize> {
    let mut report = Report::default();
    let core = rust_sources(root, &["crates/sace-engine/src", "crates/sace-mcp/src"])?;
    for src in &core {
        report.add(
            'A',
            src,
            language_boundary(src),
            LANGUAGE_HEURISTIC_ALLOWLIST,
        );
    }
    let server = rust_sources(root, &["crates/sace-server/src"])?;
    for src in server
        .iter()
        .filter(|s| s.path == "crates/sace-server/src/sgp_http.rs")
    {
        report.add('B', src, blocking_sleeps(src), &[]);
    }
    let mut global_dirs = vec!["crates/sace-mcp/src".to_string()];
    global_dirs.extend(adapter_src_dirs(root)?);
    let global_refs: Vec<&str> = global_dirs.iter().map(String::as_str).collect();
    let globals = rust_sources(root, &global_refs)?;
    for src in &globals {
        report.add('C', src, global_statics(src), GLOBAL_STATIC_ALLOWLIST);
        if src.path.starts_with("crates/sace-adapter-") {
            report.add('L', src, nested_live_symbol_scans(src), &[]);
        }
    }
    let script_path = root.join("models").join("check.sh");
    let script = fs::read_to_string(&script_path)
        .map_err(|e| format!("cannot read {}: {e}", script_path.display()))?;
    for f in quint_tautologies(&script) {
        report
            .errors
            .push(format!("models/check.sh:{}: [D] {}", f.line, f.message));
    }
    report.errors.extend(lean_soundness_errors(root)?);
    let mut saw_sgp = false;
    for src in core
        .iter()
        .filter(|s| s.path == "crates/sace-mcp/src/sgp.rs")
    {
        saw_sgp = true;
        report.add('E', src, sgp_deferred_staging(src), &[]);
    }
    if !saw_sgp {
        report.errors.push(
            "crates/sace-mcp/src/sgp.rs:1: [E] missing SGP pipeline file; Rule E cannot verify \
             deferred staging (#313)"
                .into(),
        );
    }
    let all_dirs = all_crate_src_dirs(root)?;
    let all_refs: Vec<&str> = all_dirs.iter().map(String::as_str).collect();
    let mut sources = load_rust_sources(root, &all_refs)?;
    let test_modules = test_module_paths(&sources);
    let line_cap = production_file_line_cap(root)?;
    let mut production_count = 0;
    for src in sources.iter().filter(|src| !in_modules(src, &test_modules)) {
        production_count += 1;
        report.add(
            'F',
            src,
            production_file_size(src, line_cap),
            LARGE_FILE_ALLOWLIST,
        );
        report.add('G', src, single_scratch_dir(src), &[]);
        report.add('H', src, single_http_client(src), &[]);
        report.add('I', src, hardcoded_python(src), &[]);
        report.add('J', src, raw_rest_canonicalize(src), &[]);
    }
    for src in rust_sources(root, &["xtask/src"])? {
        report.add('I', &src, hardcoded_python(&src), &[]);
    }

    let test_dirs: Vec<String> = all_dirs
        .iter()
        .map(|dir| format!("{}/tests", dir.trim_end_matches("/src")))
        .collect();
    let test_refs: Vec<&str> = test_dirs.iter().map(String::as_str).collect();
    sources.extend(load_rust_sources(root, &test_refs)?);
    let unix_modules: Vec<String> = sources
        .iter()
        .filter(|src| src.views.code.contains("unix"))
        .flat_map(|src| module_paths(&src.path, &unix_scope(&src.views.code).1))
        .collect();
    for src in sources.iter().filter(|src| !in_modules(src, &unix_modules)) {
        report.add('K', src, unix_test_commands(src), &[]);
    }
    report.stale('A', LANGUAGE_HEURISTIC_ALLOWLIST);
    report.stale('C', GLOBAL_STATIC_ALLOWLIST);
    report.stale('F', LARGE_FILE_ALLOWLIST);
    if report.errors.is_empty() {
        Ok(production_count + 1)
    } else {
        Err(format!(
            "architecture rules violated (see `cargo xtask check-architecture`, AGENTS.md §3):\n  {}",
            report.errors.join("\n  ")
        ))
    }
}

/// Collected errors plus the allowlist entries that matched something.
#[derive(Debug, Default)]
struct Report {
    errors: Vec<String>,
    used: BTreeSet<(char, &'static str, &'static str)>,
}

impl Report {
    fn add(&mut self, rule: char, src: &RustSource, findings: Vec<Finding>, allow: &[Allow]) {
        for f in findings {
            if let Some((path, key, _)) = allow
                .iter()
                .find(|(path, key, _)| *path == src.path && *key == f.key)
            {
                self.used.insert((rule, path, key));
            } else {
                self.errors
                    .push(format!("{}:{}: [{rule}] {}", src.path, f.line, f.message));
            }
        }
    }

    fn stale(&mut self, rule: char, allow: &[Allow]) {
        for (path, key, _) in allow {
            if !self.used.contains(&(rule, *path, *key)) {
                self.errors.push(format!(
                    "{path}: [{rule}] stale allowlist entry `{key}` in xtask/src/arch.rs matches \
                     nothing; delete it so the list only shrinks"
                ));
            }
        }
    }
}

/// Every `crates/*/src` directory in the workspace, sorted.
fn all_crate_src_dirs(root: &Path) -> Result<Vec<String>> {
    let crates = root.join("crates");
    let entries =
        fs::read_dir(&crates).map_err(|e| format!("cannot read {}: {e}", crates.display()))?;
    let mut dirs: Vec<String> = entries
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|name| crates.join(name).join("src").is_dir())
        .map(|name| format!("crates/{name}/src"))
        .collect();
    dirs.sort();
    Ok(dirs)
}

/// `crates/sace-adapter-*/src` directories, sorted.
fn adapter_src_dirs(root: &Path) -> Result<Vec<String>> {
    let crates = root.join("crates");
    let entries =
        fs::read_dir(&crates).map_err(|e| format!("cannot read {}: {e}", crates.display()))?;
    let mut dirs: Vec<String> = entries
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|name| name.starts_with("sace-adapter-"))
        .filter(|name| crates.join(name).join("src").is_dir())
        .map(|name| format!("crates/{name}/src"))
        .collect();
    dirs.sort();
    Ok(dirs)
}

/// A Rust file with its lexical views and the lines that belong to test-only items.
#[derive(Debug)]
pub(crate) struct RustSource {
    /// Repo-relative path with `/` separators.
    pub(crate) path: String,
    views: RustViews,
    test_lines: BTreeSet<usize>,
    /// Names of out-of-line `#[cfg(test)] mod name;` declarations.
    test_mods: Vec<String>,
}

impl RustSource {
    pub(crate) fn parse(path: &str, text: &str) -> Self {
        let views = rust_views(text);
        let (test_lines, test_mods) = test_scope(&views.code);
        Self {
            path: path.to_string(),
            views,
            test_lines,
            test_mods,
        }
    }

    fn is_test_line(&self, line: usize) -> bool {
        self.test_lines.contains(&line)
    }

    /// Repo-relative paths of out-of-line test modules.
    fn test_module_prefixes(&self) -> Vec<String> {
        module_paths(&self.path, &self.test_mods)
    }
}

/// Every production Rust file, excluding out-of-line test modules.
fn rust_sources(root: &Path, dirs: &[&str]) -> Result<Vec<RustSource>> {
    let mut sources = load_rust_sources(root, dirs)?;
    let test_modules = test_module_paths(&sources);
    sources.retain(|src| !in_modules(src, &test_modules));
    Ok(sources)
}

fn load_rust_sources(root: &Path, dirs: &[&str]) -> Result<Vec<RustSource>> {
    let mut files: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let abs = root.join(dir);
        if abs.is_dir() {
            collect_files(&abs, "rs", &mut files)?;
        }
    }
    let mut sources = Vec::new();
    for file in files {
        let text = fs::read_to_string(&file)
            .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        let rel = file.strip_prefix(root).unwrap_or(&file);
        let rel = rel.to_string_lossy().replace('\\', "/");
        sources.push(RustSource::parse(&rel, &text));
    }
    Ok(sources)
}

fn test_module_paths(sources: &[RustSource]) -> Vec<String> {
    sources
        .iter()
        .flat_map(RustSource::test_module_prefixes)
        .collect()
}

fn in_modules(src: &RustSource, modules: &[String]) -> bool {
    modules.iter().any(|path| {
        if path.ends_with('/') {
            src.path.starts_with(path.as_str())
        } else {
            src.path == *path
        }
    })
}

fn module_paths(path: &str, modules: &[String]) -> Vec<String> {
    let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = file.strip_suffix(".rs").unwrap_or(file);
    let base = if matches!(stem, "lib" | "main" | "mod") {
        dir.to_string()
    } else {
        format!("{dir}/{stem}")
    };
    modules
        .iter()
        .flat_map(|name| [format!("{base}/{name}.rs"), format!("{base}/{name}/")])
        .collect()
}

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
fn lean_soundness_errors(root: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    collect_files(&root.join("proofs/SACE"), "lean", &mut files)?;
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
fn shell_words(line: &str) -> Vec<String> {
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

/// Three same-shaped views of a Rust file (newlines kept, so line numbers match): `code` with
/// comments and literal contents blanked to spaces, and `strings` / `comments` holding only
/// string-literal contents / comments (everything else becomes `\0`, so separate literals never
/// join into one needle).
#[derive(Debug, Default)]
struct RustViews {
    code: String,
    strings: String,
    comments: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Code,
    Comment,
    Literal,
}

fn rust_views(src: &str) -> RustViews {
    let chars: Vec<char> = src.chars().collect();
    let kinds = classify(&chars);
    let mut views = RustViews::default();
    for (&c, &kind) in chars.iter().zip(&kinds) {
        if c == '\n' || c == '\r' {
            views.code.push(c);
            views.strings.push(c);
            views.comments.push(c);
            continue;
        }
        let pick = |want: Kind, blank: char| if kind == want { c } else { blank };
        views.code.push(pick(Kind::Code, ' '));
        views.strings.push(pick(Kind::Literal, '\0'));
        views.comments.push(pick(Kind::Comment, '\0'));
    }
    views
}

/// Classify every char as code, comment, or string / char literal content (delimiters are code).
fn classify(chars: &[char]) -> Vec<Kind> {
    let mut kinds = vec![Kind::Code; chars.len()];
    let at = |k: usize| chars.get(k).copied();
    let mut i = 0;
    while i < chars.len() {
        match (chars[i], at(i + 1)) {
            ('/', Some('/')) => {
                let end = chars[i..]
                    .iter()
                    .position(|&c| c == '\n')
                    .map_or(chars.len(), |p| i + p);
                kinds[i..end].fill(Kind::Comment);
                i = end;
            }
            ('/', Some('*')) => {
                let end = block_comment_end(chars, i);
                kinds[i..end].fill(Kind::Comment);
                i = end;
            }
            ('"', _) => {
                let end = string_end(chars, i + 1);
                kinds[i + 1..end].fill(Kind::Literal);
                i = end + 1;
            }
            ('r', Some('"' | '#')) if raw_prefix_ok(chars, i) => {
                let quote = i + 1 + chars[i + 1..].iter().take_while(|&&c| c == '#').count();
                if at(quote) == Some('"') {
                    let hashes = quote - i - 1;
                    let end = raw_string_end(chars, quote + 1, hashes);
                    kinds[quote + 1..end].fill(Kind::Literal);
                    i = end + 1 + hashes;
                } else {
                    i += 1; // raw identifier `r#name`
                }
            }
            ('\'', _) => match char_literal_end(chars, i) {
                Some(end) => {
                    kinds[i + 1..end].fill(Kind::Literal);
                    i = end + 1;
                }
                None => i += 1, // lifetime
            },
            _ => i += 1,
        }
    }
    kinds
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `r` at `i` starts a raw string (`r"`, `r#"`, `br"`) rather than ending an identifier.
fn raw_prefix_ok(chars: &[char], i: usize) -> bool {
    match i.checked_sub(1).map(|p| chars[p]) {
        None => true,
        Some('b' | 'c') => i < 2 || !is_ident(chars[i - 2]),
        Some(p) => !is_ident(p),
    }
}

/// Index just past the (nested) block comment starting at `start`.
fn block_comment_end(chars: &[char], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < chars.len() {
        match (chars[i], chars.get(i + 1).copied()) {
            ('/', Some('*')) => {
                depth += 1;
                i += 2;
            }
            ('*', Some('/')) => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    chars.len()
}

/// Index of the closing `"` of a string whose content starts at `start` (or the end of input).
fn string_end(chars: &[char], start: usize) -> usize {
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '"' => return i,
            _ => i += 1,
        }
    }
    chars.len()
}

/// Index of the `"` that, followed by `hashes` `#`s, closes a raw string.
fn raw_string_end(chars: &[char], start: usize, hashes: usize) -> usize {
    (start..chars.len())
        .find(|&i| chars[i] == '"' && (1..=hashes).all(|h| chars.get(i + h).copied() == Some('#')))
        .unwrap_or(chars.len())
}

/// Index of the closing `'` of a char literal at `start`, or `None` for a lifetime.
fn char_literal_end(chars: &[char], start: usize) -> Option<usize> {
    match chars.get(start + 1).copied() {
        Some('\\') => (start + 3..chars.len().min(start + 12)).find(|&i| chars[i] == '\''),
        Some(c) if c != '\'' && chars.get(start + 2).copied() == Some('\'') => Some(start + 2),
        _ => None,
    }
}

/// 1-based lines covered by `#[cfg(test)]`-gated items, and the names of out-of-line
/// `#[cfg(test)] mod name;` modules. An inner `#![cfg(test)]` marks the whole file.
fn test_scope(code: &str) -> (BTreeSet<usize>, Vec<String>) {
    let chars: Vec<char> = code.chars().collect();
    let line_of = |pos: usize| 1 + chars[..pos].iter().filter(|&&c| c == '\n').count();
    let last_line = line_of(chars.len());
    let mut lines = BTreeSet::new();
    let mut mods = Vec::new();
    let mut i = 0;
    while i + 1 < chars.len() {
        if chars[i] != '#' {
            i += 1;
            continue;
        }
        let inner = chars[i + 1] == '!';
        let open = if inner { i + 2 } else { i + 1 };
        if chars.get(open).copied() != Some('[') {
            i += 1;
            continue;
        }
        let attr_end = matching_close(&chars, open);
        let attr: String = chars[open..attr_end]
            .iter()
            .filter(|c| !c.is_whitespace())
            .collect();
        if !is_test_cfg(&attr) {
            i = attr_end;
            continue;
        }
        if inner {
            lines.extend(1..=last_line);
            return (lines, mods);
        }
        let item_end = item_end(&chars, attr_end);
        let item: String = chars[attr_end..item_end].iter().collect();
        if let Some(name) = out_of_line_mod(&item) {
            mods.push(name);
        }
        lines.extend(line_of(i)..=line_of(item_end.saturating_sub(1).max(i)));
        i = item_end;
    }
    (lines, mods)
}

/// `[cfg(test)]` or `[cfg(all(test, ...))]`, whitespace removed.
fn is_test_cfg(attr: &str) -> bool {
    attr == "[cfg(test)]" || attr.starts_with("[cfg(all(test,") || attr == "[cfg(all(test))]"
}

/// Index just past the bracket that closes the one at `open` (or the end of input).
fn matching_close(chars: &[char], open: usize) -> usize {
    let mut depth = 0usize;
    for (i, &c) in chars.iter().enumerate().skip(open) {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    chars.len()
}

/// Index just past the item that starts at `from` (after its attribute): skips further
/// attributes, then ends at a top-level `;` or the `}` matching the item's first `{`.
fn item_end(chars: &[char], from: usize) -> usize {
    let mut depth = 0usize;
    let mut i = from;
    while i < chars.len() {
        match chars[i] {
            '#' if depth == 0 && chars.get(i + 1).copied() == Some('[') => {
                i = matching_close(chars, i + 1);
                continue;
            }
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            '{' => return matching_close(chars, i),
            ';' if depth == 0 => return i + 1,
            _ => {}
        }
        i += 1;
    }
    chars.len()
}

/// `name` of an item text `mod name;` / `pub(crate) mod name;`.
fn out_of_line_mod(item: &str) -> Option<String> {
    let item = item.trim();
    let body = item.strip_suffix(';')?;
    let mut words = body.split_whitespace();
    let mut word = words.next()?;
    if word.starts_with("pub") {
        word = words.next()?;
    }
    if word != "mod" {
        return None;
    }
    let name = words.next()?;
    (words.next().is_none() && name.chars().all(is_ident)).then(|| name.to_string())
}

/// Byte offsets of whole-word occurrences of `word` in `line`.
fn word_positions(line: &str, word: &str) -> Vec<usize> {
    let chars: Vec<char> = line.chars().collect();
    char_word_positions(&chars, word)
}

/// Char indices of occurrences of `word` in `chars` not glued to identifier chars.
fn char_word_positions(chars: &[char], word: &str) -> Vec<usize> {
    let word: Vec<char> = word.chars().collect();
    if word.is_empty() || chars.len() < word.len() {
        return Vec::new();
    }
    (0..=chars.len() - word.len())
        .filter(|&i| chars[i..i + word.len()] == word[..])
        .filter(|&i| i == 0 || !is_ident(chars[i - 1]))
        .filter(|&i| chars.get(i + word.len()).is_none_or(|&c| !is_ident(c)))
        .collect()
}

/// Rule E (#313): `crates/sace-mcp/src/sgp.rs` production code must wire deferred staging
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
fn production_file_line_cap(root: &Path) -> Result<usize> {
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
fn hardcoded_python(src: &RustSource) -> Vec<Finding> {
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
fn raw_rest_canonicalize(src: &RustSource) -> Vec<Finding> {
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
fn unix_test_commands(src: &RustSource) -> Vec<Finding> {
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

fn source_line(code: &[char], pos: usize) -> usize {
    1 + code[..pos].iter().filter(|&&c| c == '\n').count()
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

fn match_token(code: &[char], start: usize, token: &str) -> Option<usize> {
    let start = start
        + code[start..]
            .iter()
            .take_while(|c| c.is_whitespace())
            .count();
    let mut chars = code[start..].iter().copied();
    token
        .chars()
        .all(|c| chars.next() == Some(c))
        .then_some(start + token.len())
}

fn string_value(literal: &str) -> Option<&str> {
    let quoted = if let Some(raw) = literal.strip_prefix('r') {
        let after_hashes = raw.trim_start_matches('#');
        after_hashes.strip_suffix(&raw[..raw.len() - after_hashes.len()])?
    } else {
        literal
    };
    quoted.strip_prefix('"')?.strip_suffix('"')
}

/// Track character ranges so a Unix-gated item cannot exempt its same-line sibling.
fn unix_scope(code: &str) -> (Vec<std::ops::Range<usize>>, Vec<String>) {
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
fn nested_live_symbol_scans(src: &RustSource) -> Vec<Finding> {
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

#[cfg(test)]
mod tests {
    use super::{
        PRODUCTION_FILE_MAX_LINES, RustSource, blocking_sleeps, global_statics, language_boundary,
        production_file_size, quint_tautologies, sgp_deferred_staging, shell_words,
        single_http_client, single_scratch_dir,
    };

    fn lines<F: Fn(&RustSource) -> Vec<super::Finding>>(scan: F, src: &str) -> Vec<usize> {
        scan(&RustSource::parse("crates/x/src/a.rs", src))
            .iter()
            .map(|f| f.line)
            .collect()
    }

    #[test]
    fn live_symbol_scan_ratchet_distinguishes_loop_headers_and_bodies() {
        let src = RustSource::parse(
            "crates/sace-adapter-demo/src/validate.rs",
            r#"
fn overlay(snapshot: &Snapshot) {
    for (_, symbol) in snapshot.live_symbols() {
        trace(symbol);
    }
    for (id, container) in snapshot.containers.iter().filter(|(_, c)| usable(c)) {
        // snapshot.live_symbols() in a comment is fine.
        trace("snapshot.live_symbols()");
        let bad = snapshot
            .live_symbols()
            .filter(|(_, symbol)| &symbol.container_id == id);
        trace(container);
    }
}
#[cfg(test)]
fn fixture(snapshot: &Snapshot) {
    for _ in &snapshot.containers {
        let fine = snapshot.live_symbols();
    }
}
"#,
        );
        let findings = super::nested_live_symbol_scans(&src);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].line, 10);
    }

    #[test]
    fn rule_a_flags_language_heuristics_in_production_strings() {
        let planted = "fn wild(t: &str) -> bool {\n    t.starts_with(\"import . \")\n}\n\
                       fn roots() -> [&'static str; 1] { [\"src/lib.rs\"] }\n\
                       fn m(b: &str) -> bool { b.contains(\"#[proc_macro\") || b.contains(r#\"macro_rules!\"#) }\n\
                       use crate::merge3::squeeze_blank_lines;\n";
        assert_eq!(lines(language_boundary, planted), vec![2, 4, 5, 5, 6]);
        let escaped_quote = r#"fn q(c: char) -> bool { matches!(c, '\''|'"') }
fn leak() -> &'static str { "import ." }"#;
        assert_eq!(lines(language_boundary, escaped_quote), vec![2]);
    }

    #[test]
    fn rule_a_passes_clean_code_comments_and_test_modules() {
        let clean = "//! Rust's `src/lib.rs` and Go's `import .` are adapter concerns.\n\
                     /// `macro_rules!` bodies are opaque.\n\
                     macro_rules! tools { () => {} }\n\
                     fn path() -> &'static str { \"src/main.go\" }\n\
                     fn split(a: &str, b: &str) -> String { format!(\"{a}import\", ) + \". x\" + b }\n\
                     #[cfg(test)]\nmod tests {\n    const F: &str = \"src/lib.rs\";\n    \
                     fn s() { squeeze_blank_lines(\"#[proc_macro\"); }\n}\n\
                     #[cfg(all(test, unix))]\nfn unix_only() { let _ = \"import . x\"; }\n";
        assert_eq!(lines(language_boundary, clean), Vec::<usize>::new());
    }

    #[test]
    fn out_of_line_test_modules_are_exempt() {
        let src = RustSource::parse("crates/x/src/resolve.rs", "#[cfg(test)]\nmod tests;\n");
        assert_eq!(
            src.test_module_prefixes(),
            vec![
                "crates/x/src/resolve/tests.rs",
                "crates/x/src/resolve/tests/"
            ]
        );
        let lib = RustSource::parse("crates/x/src/lib.rs", "#[cfg(test)]\npub(crate) mod t;\n");
        assert_eq!(
            lib.test_module_prefixes(),
            vec!["crates/x/src/t.rs", "crates/x/src/t/"]
        );
    }

    #[test]
    fn rule_b_flags_sleep_on_async_paths_and_allows_marked_spawn_blocking() {
        let planted = "async fn h() {\n    std::thread::sleep(D);\n}\n\
                       impl Drop for G {\n    fn drop(&mut self) {\n        thread::sleep(D); // sace-arch:allow-blocking\n    }\n}\n\
                       async fn unmarked() {\n    tokio::task::spawn_blocking(move || {\n        std::thread::sleep(D);\n    }).await;\n}\n";
        assert_eq!(lines(blocking_sleeps, planted), vec![2, 6, 11]);
        let clean = "async fn h() {\n    tokio::task::spawn_blocking(move || {\n        \
                     // sace-arch:allow-blocking: SQLite busy retry off the async worker\n        \
                     std::thread::sleep(D);\n    })\n    .await;\n}\n\
                     // \"std::thread::sleep\" in prose is fine\n\
                     #[cfg(test)]\nmod tests {\n    fn slow() { std::thread::sleep(D); }\n}\n";
        assert_eq!(lines(blocking_sleeps, clean), Vec::<usize>::new());
    }

    #[test]
    fn rule_c_flags_global_once_lock_and_atomic_statics() {
        let planted = "static LAST_MIRROR_MTIME: AtomicU64 = AtomicU64::new(0);\n\
                       pub(crate) static SCRATCH_ROOT_OVERRIDE: std::sync::OnceLock<PathBuf> =\n    \
                       std::sync::OnceLock::new();\n\
                       fn f() {\n    static mut HITS: AtomicUsize = AtomicUsize::new(0);\n}\n";
        let src = RustSource::parse("crates/x/src/a.rs", planted);
        let found: Vec<(usize, String)> = global_statics(&src)
            .into_iter()
            .map(|f| (f.line, f.key))
            .collect();
        assert_eq!(
            found,
            vec![
                (1, "LAST_MIRROR_MTIME".to_string()),
                (2, "SCRATCH_ROOT_OVERRIDE".to_string()),
                (5, "HITS".to_string()),
            ]
        );
        let clean = "static NAMES: [&str; 2] = [\"a\", \"b\"];\nconst N: AtomicU64 = AtomicU64::new(0);\n\
                     fn f(x: &'static str) -> &'static str { x }\n\
                     // static CACHE: OnceLock<u8>\n\
                     #[cfg(test)]\nmod tests {\n    static NEXT: AtomicU64 = AtomicU64::new(0);\n}\n";
        assert_eq!(lines(global_statics, clean), Vec::<usize>::new());
    }

    #[test]
    fn rule_d_flags_one_step_sims_only() {
        let planted = "check_x() {\n  sim $f \"real: rules\" real3 \"rules\" 1 1 ok\n  \
                       sim \"$f\" 'bug: x' bug \"rules\" \\\n    1 1 violation\n}\n";
        let found: Vec<usize> = quint_tautologies(planted).iter().map(|f| f.line).collect();
        assert_eq!(found, vec![2, 3]);
        let clean = "sim() {\n  local f=\"$1\"\n}\n# sim $f \"x\" m \"inv\" 1 1 ok\n\
                     sim $f \"sim6 stress\" sim6 \"a and b\" 10000 18 ok\n\
                     tlc $f \"real\" real3 \"rules\" ok\n";
        assert!(quint_tautologies(clean).is_empty());
    }

    #[test]
    fn rule_d_scans_nested_lean_files_and_ignores_comments() {
        let repo = sace_host::ScratchDir::new("sace-rule-d").unwrap();
        let proof_dir = repo.path().join("proofs/SACE/Nested");
        std::fs::create_dir_all(&proof_dir).unwrap();
        let file = proof_dir.join("Proof.lean");
        let clean = concat!(
            "-- sorry admit axiom\n",
            "/- sorry /- axiom inner : Prop -/ admit\n",
            "   axiom outer : Prop -/\n",
            "def message := \"sorry\"\n",
        );
        std::fs::write(&file, clean).unwrap();
        assert!(
            super::lean_soundness_errors(repo.path())
                .unwrap()
                .is_empty()
        );

        std::fs::write(
            &file,
            format!(
                "{clean}example : True := by sorry\nexample : True := by admit\naxiom foo : Prop\n"
            ),
        )
        .unwrap();
        let errors = super::lean_soundness_errors(repo.path()).unwrap();
        assert_eq!(errors.len(), 3);
        for (error, (line, token)) in errors
            .iter()
            .zip([(5, "sorry"), (6, "admit"), (7, "axiom")])
        {
            assert!(error.ends_with(&format!(
                "Proof.lean:{line}: [D] forbidden Lean token `{token}`"
            )));
        }
    }

    #[test]
    fn rule_e_requires_deferred_staging_in_sgp_production_code() {
        let wired = "fn stage(e: &mut Engine, tx: u64) {\n    let _s = e.begin_deferred(tx);\n    debug_assert_eq!(e.stage_mode(), StageMode::Deferred);\n}\n";
        assert!(
            sgp_deferred_staging(&RustSource::parse("crates/sace-mcp/src/sgp.rs", wired))
                .is_empty()
        );

        let missing = "fn stage() {}\n";
        let missing_keys: Vec<String> =
            sgp_deferred_staging(&RustSource::parse("crates/sace-mcp/src/sgp.rs", missing))
                .into_iter()
                .map(|f| f.key)
                .collect();
        assert_eq!(missing_keys, vec!["begin_deferred", "StageMode::Deferred"]);

        let comments_and_tests_only = "// begin_deferred + StageMode::Deferred\n\
            #[cfg(test)]\nmod tests {\n    fn t(e: &mut E) { let _ = e.begin_deferred(1); let _ = StageMode::Deferred; }\n}\n";
        let fake_keys: Vec<String> = sgp_deferred_staging(&RustSource::parse(
            "crates/sace-mcp/src/sgp.rs",
            comments_and_tests_only,
        ))
        .into_iter()
        .map(|f| f.key)
        .collect();
        assert_eq!(fake_keys, vec!["begin_deferred", "StageMode::Deferred"]);
    }

    #[test]
    fn shell_words_handles_quotes_and_escapes() {
        assert_eq!(
            shell_words("sim $f \"a b\" 'c d' e\\ f # tail"),
            vec!["sim", "$f", "a b", "c d", "e f"]
        );
    }

    #[test]
    fn rule_f_flags_oversized_production_files_above_cap() {
        let ok = "fn a() {}
"
        .repeat(PRODUCTION_FILE_MAX_LINES);
        assert!(
            production_file_size(
                &RustSource::parse("crates/x/src/a.rs", &ok),
                PRODUCTION_FILE_MAX_LINES
            )
            .is_empty()
        );

        let too_big = "fn a() {}
"
        .repeat(PRODUCTION_FILE_MAX_LINES + 1);
        let found = production_file_size(
            &RustSource::parse("crates/x/src/a.rs", &too_big),
            PRODUCTION_FILE_MAX_LINES,
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].key, "max_lines");
    }

    #[test]
    fn rule_f_reads_the_cap_from_sace_toml_policy() {
        let repo = sace_host::ScratchDir::new("sace-rule-f").unwrap();
        let config = repo.path().join("sace.toml");
        assert_eq!(
            super::production_file_line_cap(repo.path()).unwrap(),
            PRODUCTION_FILE_MAX_LINES
        );
        std::fs::write(&config, "[repo]\nmax_container_lines = 1\n").unwrap();
        assert_eq!(
            super::production_file_line_cap(repo.path()).unwrap(),
            PRODUCTION_FILE_MAX_LINES
        );

        std::fs::write(
            &config,
            "[policy] # comment\r\nmax_container_lines = +2 # cap\r\n[other]\r\nmax_container_lines = 1\r\n",
        )
        .unwrap();
        let cap = super::production_file_line_cap(repo.path()).unwrap();
        assert_eq!(cap, 2);
        let source = RustSource::parse("crates/x/src/a.rs", "fn a() {}\nfn b() {}\nfn c() {}\n");
        let findings = production_file_size(&source, cap);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].line, 3);
    }

    #[test]
    fn rule_g_flags_custom_scratch_dir_implementations_in_production_code() {
        let planted = "struct ScratchDirectory(PathBuf);
                       impl Drop for ScratchDirectory {
    fn drop(&mut self) {}
}
                       pub struct ScratchDir(PathBuf);
";
        assert_eq!(lines(single_scratch_dir, planted), vec![1, 2, 5]);

        let canonical = RustSource::parse("crates/sace-host/src/scratch.rs", planted);
        assert!(single_scratch_dir(&canonical).is_empty());

        let clean = "pub(crate) struct ScratchDir(sace_host::ScratchDir);
                     #[cfg(test)]
mod tests {
    struct Scratch(PathBuf);
    impl Drop for Scratch { fn drop(&mut self) {} }
}
";
        assert_eq!(lines(single_scratch_dir, clean), Vec::<usize>::new());
    }

    #[test]
    fn rule_h_flags_ad_hoc_tls_and_http1_clients_outside_http_client() {
        let planted = "fn c() {
    let _ = rustls::ClientConfig::builder();
                           let _ = ClientConfig::builder_with_provider(p);
                           let _ = hyper::client::conn::http1::handshake(io);
}
";
        assert_eq!(lines(single_http_client, planted), vec![2, 3, 4]);

        let canonical = RustSource::parse("crates/sace-server/src/http_client.rs", planted);
        assert!(single_http_client(&canonical).is_empty());

        let clean = "// ClientConfig::builder in comment is fine
                     #[cfg(test)]
mod tests {
    fn t() { let _ = ClientConfig::builder(); let _ = http1::handshake(io); }
}
";
        assert_eq!(lines(single_http_client, clean), Vec::<usize>::new());
    }

    #[test]
    fn rule_i_flags_direct_python3_calls_outside_host() {
        let source = r##"
sace_host::command("python3");
sace_host :: program_command(
    /* interpreter */ r#"python3"#, cwd);
sace_host::resolve_program("python3", env);
other::command("python3");
sace_host::python_command(None);
// sace_host::command("python3");
let sample = "sace_host::command(\"python3\")";
#[cfg(test)]
fn probe() { sace_host::command("python3"); }
"##;
        assert_eq!(lines(super::hardcoded_python, source), vec![2, 3, 5]);
        let host = RustSource::parse("crates/sace-host/src/program.rs", source);
        assert!(super::hardcoded_python(&host).is_empty());
    }

    #[test]
    fn rule_j_flags_raw_calls_in_rest_production() {
        let source = r#"
fn canonical_repo_root(path: &Path) {
    sace_host::validate_lexical_path(path);
    sace_host::canonical_plain(path);
}
fn handler() {
    std::fs::canonicalize(path);
    fs::canonicalize(path);
    path
        .canonicalize();
    sace_host::canonical_plain(path);
    canonical_plain(path);
    canonical_repo_root(path);
    let example = "path.canonicalize()";
}
#[cfg(test)]
fn fixture() {
    path.canonicalize();
    sace_host::canonical_plain(path);
}
"#;
        let findings = |path| {
            super::raw_rest_canonicalize(&RustSource::parse(path, source))
                .into_iter()
                .map(|finding| finding.line)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            findings("crates/sace-server/src/rest.rs"),
            vec![7, 8, 10, 11, 12]
        );
        assert_eq!(
            findings("crates/sace-server/src/rest/upload_stream.rs"),
            vec![7, 8, 10, 11, 12]
        );
        assert!(findings("crates/sace-server/src/rest_client.rs").is_empty());
    }

    #[test]
    fn rule_k_flags_ungated_unix_programs_even_in_tests() {
        let source = r#"
#[cfg(test)]
mod tests {
    fn probe() {
        TestRunSpec::new("cat", args);
        TestRunSpec :: new(
            "sleep", args);
    }
    #[cfg(all(test, any(unix, windows)))]
    fn either() { TestRunSpec::new("env", args); }
    #[cfg(unix)] fn gated() {} fn sibling() { TestRunSpec::new("sh", args); }
    #[cfg(all(test, unix))]
    fn unix_only() { TestRunSpec::new("sh", args); }
    mod nested {
        #![cfg(unix)]
        fn unix_only() { TestRunSpec::new("cat", args); }
    }
    fn portable() { TestRunSpec::new("cargo", args); }
}
"#;
        assert_eq!(lines(super::unix_test_commands, source), vec![5, 6, 10, 11]);
        let integration = "#![cfg(unix)]\nfn child() { TestRunSpec::new(\"env\", args); }";
        assert!(lines(super::unix_test_commands, integration).is_empty());
        let (_, modules) = super::unix_scope("#[cfg(unix)]\nmod unix_tests;\nmod portable;");
        assert_eq!(modules, vec!["unix_tests"]);
    }
}
