//! `cargo xtask check-architecture`: deterministic static checks for the repository's hard
//! boundaries (`AGENTS.md` §3, `REVIEW.md`). Each rule is a ratchet: a bug class found in review
//! becomes a rule here so it cannot come back.
//!
//! - **A, language-agnostic core:** no language-specific syntax heuristics (`"import ."`,
//!   `"src/lib.rs"`, `"macro_rules!"`, `"#[proc_macro"` string literals, `squeeze_blank_lines`) in
//!   `sace-engine` / `sace-sgp` production code.
//! - **B, async hygiene:** no `std::thread::sleep` in `sace-server/src/sgp_http{,.rs,/*}` unless
//!   it sits inside a `spawn_blocking(...)` call and carries a `// sace-arch:allow-blocking`
//!   comment.
//! - **C, no unchecked process-global state:** every `static` holding a `OnceLock` or an `Atomic*`
//!   in `sace-adapter-*` / `sace-sgp` must be listed in [`GLOBAL_STATIC_ALLOWLIST`].
//! - **D, proof honesty:** `models/check.sh` has no 1-sample, 1-step `sim ... 1 1` check, which
//!   only evaluates the initial state. Lean proofs under `proofs/` contain no proof holes
//!   or custom axioms.
//! - **E, deferred SGP staging (#313):** `sace-sgp/src/sgp.rs` keeps deferred multi-step staging.
//! - **F, production file-size cap (#310):** production `.rs` files under `crates/*/src` and
//!   `xtask/src` stay at or below `sace.toml`'s `policy.max_container_lines` (default 2,500),
//!   with a shrinking allowlist for legacy files.
//! - **G, single `ScratchDir` (#310):** no custom `ScratchDir`/`ScratchDirectory` or
//!   `impl Drop for Scratch*` in production code outside `crates/sace-host/src/scratch.rs`.
//! - **H, single `http_client` (#310):** no ad-hoc `ClientConfig::builder*` or `http1::handshake`
//!   in production code outside `crates/sace-server/src/http_client.rs`.
//! - **L, indexed adapter overlays (#327):** adapter loops can look up container members
//!   through the shared index without rescanning every live symbol for each iteration.
//! - **M, workspace crate taxonomy:** crate directories follow registered naming families and
//!   match the package names in their manifests.
//! - **N, test-cache sidecar & purity boundary (#359):** no production code outside
//!   `crates/sace-store-sqlite/` references `.test-cache.db` directly, and no production code
//!   in `crates/sace-engine/` reads `SACE_TEST_CACHE_*` environment variables.
//! - **O, exhaustive `ValidationHints` forwarding (#373):** no `..ValidationHints::default()`
//!   (or `..Default::default()` on `ValidationHints`) in adapter wrapper crates
//!   (`crates/sace-adapter-*`, `crates/sace-engine/src/router/`, `crates/sace-server/src/hot_swap.rs`).
//!
//! Test code is exempt: `#[cfg(test)]` / `#[cfg(all(test, ...))]` items and the files of
//! out-of-line `#[cfg(test)] mod x;` modules. An allowlist entry that no longer matches anything
//! is an error, so the lists only shrink.

use rules::validation_hints_default_spread;

mod lexer;
mod rules;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{Result, collect_files};

use lexer::{RustViews, rust_views, test_scope};
use rules::{
    blocking_sleeps, global_statics, hardcoded_python, language_boundary, lean_soundness_errors,
    nested_live_symbol_scans, production_file_line_cap, production_file_size, quint_tautologies,
    raw_rest_canonicalize, sgp_deferred_staging, single_http_client, single_scratch_dir,
    test_cache_boundary, unix_scope, unix_test_commands, workspace_crate_taxonomy,
};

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
        "crates/sace-sgp/src/adapter_catalog.rs",
        "EXTRA",
        "process-startup host-bundled built-in adapter specs shared across every repository",
    ),
    (
        "crates/sace-sgp/src/affected_tests.rs",
        "TEMP_ID",
        "monotonic counter for unique temporary file names",
    ),
    (
        "crates/sace-sgp/src/runtime_trace.rs",
        "NEXT_SESSION",
        "monotonic trace session id",
    ),
    (
        "crates/sace-sgp/src/test_runner.rs",
        "NEXT_RUN",
        "monotonic test run id",
    ),
    (
        "crates/sace-sgp/src/test_runner.rs",
        "SCRATCH_ROOT_OVERRIDE",
        "immutable process-wide --scratch-root set once at server startup",
    ),
    (
        "crates/sace-sgp/src/test_runner.rs",
        "SHORT_ROOT",
        "immutable once-probed Windows per-user short scratch root for this process",
    ),
];

/// Comment that marks a reviewed blocking sleep inside a `spawn_blocking` closure (rule B).
const ALLOW_BLOCKING_MARK: &str = "sace-arch:allow-blocking";

/// Rule F fallback when `sace.toml` does not set `policy.max_container_lines`.
pub(crate) const PRODUCTION_FILE_MAX_LINES: usize = 2_500;

/// Rule F shrinking allowlist for pre-existing production files above the cap (now empty — zero
/// legacy god-files remain!). Never add new entries here; split oversized modules instead.
const LARGE_FILE_ALLOWLIST: &[Allow] = &[];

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
    let core = rust_sources(root, &["crates/sace-engine/src", "crates/sace-sgp/src"])?;
    for src in &core {
        report.add(
            'A',
            src,
            language_boundary(src),
            LANGUAGE_HEURISTIC_ALLOWLIST,
        );
    }
    let server = rust_sources(root, &["crates/sace-server/src"])?;
    for src in server.iter().filter(|s| {
        s.path == "crates/sace-server/src/sgp_http.rs"
            || s.path.starts_with("crates/sace-server/src/sgp_http/")
    }) {
        report.add('B', src, blocking_sleeps(src), &[]);
    }
    let mut global_dirs = vec!["crates/sace-sgp/src".to_string()];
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
        .filter(|s| s.path == "crates/sace-sgp/src/sgp.rs")
    {
        saw_sgp = true;
        report.add('E', src, sgp_deferred_staging(src), &[]);
    }
    if !saw_sgp {
        report.errors.push(
            "crates/sace-sgp/src/sgp.rs:1: [E] missing SGP pipeline file; Rule E cannot verify \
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
        report.add('N', src, test_cache_boundary(src), &[]);
        report.add('O', src, validation_hints_default_spread(src), &[]);
    }
    for src in rust_sources(root, &["xtask/src"])? {
        production_count += 1;
        report.add(
            'F',
            &src,
            production_file_size(&src, line_cap),
            LARGE_FILE_ALLOWLIST,
        );
        report.add('I', &src, hardcoded_python(&src), &[]);
    }
    report.errors.extend(workspace_crate_taxonomy(root)?);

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
