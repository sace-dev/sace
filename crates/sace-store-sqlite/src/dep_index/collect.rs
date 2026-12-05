//! Bounded directory walks and per-ecosystem dependency symbol collection.

use super::extract::{extract_php, extract_python, extract_ts};
use super::{DEP_SYMBOL_PREFIX, DepLimits, DepSymbol, Ecosystem, LockfileKey};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Remaining file / byte budget of one ecosystem walk.
#[derive(Debug)]
struct Budget {
    files: usize,
    bytes: u64,
    max_file_bytes: u64,
    max_depth: usize,
}

impl Budget {
    fn new(limits: &DepLimits) -> Self {
        Self {
            files: limits.max_files,
            bytes: limits.max_total_bytes,
            max_file_bytes: limits.max_file_bytes,
            max_depth: limits.max_depth,
        }
    }

    /// Read `path` if it fits the budget (`None` when skipped, unreadable or not UTF-8).
    fn read(&mut self, path: &Path) -> Option<String> {
        if self.files == 0 {
            return None;
        }
        let len = fs::metadata(path).ok()?.len();
        if len > self.max_file_bytes || len > self.bytes {
            return None;
        }
        let text = fs::read_to_string(path).ok()?;
        self.files -= 1;
        self.bytes = self.bytes.saturating_sub(len);
        Some(text)
    }
}

/// Directory names never descended into.
fn skipped_dir(name: &str) -> bool {
    matches!(
        name,
        "tests"
            | "Tests"
            | "test"
            | "Test"
            | "__tests__"
            | "__pycache__"
            | "fixtures"
            | ".git"
            | ".bin"
            | ".cache"
    ) || name.ends_with(".dist-info")
        || name.ends_with(".egg-info")
}

/// Sorted entries of `dir` as `(name, path, is_dir)`; symlinks are skipped (no cycles).
fn sorted_entries(dir: &Path) -> Vec<(String, PathBuf, bool)> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(String, PathBuf, bool)> = rd
        .filter_map(Result::ok)
        .filter_map(|e| {
            let ft = e.file_type().ok()?;
            if ft.is_symlink() {
                return None;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            Some((name, e.path(), ft.is_dir()))
        })
        .collect();
    out.sort();
    out
}

/// Every file under `root` (sorted, depth-bounded) whose name satisfies `accept`.
fn walk_files(root: &Path, max_depth: usize, accept: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let entries = sorted_entries(&dir);
        // Push sub-directories in reverse so the walk stays in sorted (pre-)order.
        let mut subdirs = Vec::new();
        for (name, path, is_dir) in entries {
            if is_dir {
                if depth < max_depth && !skipped_dir(&name) {
                    subdirs.push((path, depth + 1));
                }
            } else if accept(&name) {
                out.push(path);
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }
    out
}

/// Whether `name` ends with `suffix`, ignoring ASCII case.
fn has_suffix_ci(name: &str, suffix: &str) -> bool {
    name.len()
        .checked_sub(suffix.len())
        .and_then(|start| name.get(start..))
        .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}

/// `path` relative to `root` with `/` separators.
fn rel_path(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Extract every keyed ecosystem's symbols (bounded by `limits`).
pub(super) fn collect_symbols(
    repo_root: &Path,
    key: &LockfileKey,
    limits: &DepLimits,
) -> BTreeMap<Ecosystem, Vec<DepSymbol>> {
    let mut out = BTreeMap::new();
    for eco in key.ecosystems() {
        let mut budget = Budget::new(limits);
        let raw = match eco {
            Ecosystem::Php => collect_php(repo_root, &mut budget, limits),
            Ecosystem::Node => collect_node(repo_root, &mut budget, limits),
            Ecosystem::Python => collect_python(repo_root, &mut budget, limits),
            Ecosystem::Rust => Vec::new(),
        };
        out.insert(eco, dedupe_ids(raw));
    }
    out
}

/// Make symbol ids unique (`~2`, `~3`, ... for overloads and re-declarations).
fn dedupe_ids(symbols: Vec<DepSymbol>) -> Vec<DepSymbol> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    symbols
        .into_iter()
        .map(|mut s| {
            let n = seen.entry(s.symbol_id.clone()).or_insert(0);
            *n += 1;
            if *n > 1 {
                s.symbol_id = format!("{}~{n}", s.symbol_id);
            }
            s
        })
        .collect()
}

/// A declaration found by an extractor, before it becomes a [`DepSymbol`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Decl {
    pub(super) kind: &'static str,
    pub(super) name: String,
    pub(super) namespace: String,
    /// Qualified name used in the symbol id (`Model::save`, `demo.Foo`).
    pub(super) qualified: String,
    pub(super) contract: String,
    pub(super) doc: String,
    pub(super) body: String,
}

/// Turn the declarations of one file into symbols.
fn file_symbols(
    eco: Ecosystem,
    language: &str,
    package: &str,
    path: &str,
    decls: Vec<Decl>,
) -> Vec<DepSymbol> {
    decls
        .into_iter()
        .map(|d| DepSymbol {
            symbol_id: format!(
                "{DEP_SYMBOL_PREFIX}{}:{package}:{path}#{}",
                eco.tag(),
                d.qualified
            ),
            package: package.to_string(),
            path: path.to_string(),
            language: language.to_string(),
            kind: d.kind.to_string(),
            display_name: d.name,
            namespace: d.namespace,
            contract: d.contract,
            doc: d.doc,
            body: d.body,
        })
        .collect()
}

/// PHP: `vendor/<vendor>/<pkg>/src/**/*.php` (the package root when it has no `src/`).
fn collect_php(repo_root: &Path, budget: &mut Budget, limits: &DepLimits) -> Vec<DepSymbol> {
    let vendor = repo_root.join("vendor");
    let mut out = Vec::new();
    for (vname, vpath, is_dir) in sorted_entries(&vendor) {
        if !is_dir || vname.starts_with('.') || vname == "bin" || vname == "composer" {
            continue;
        }
        for (pname, ppath, is_dir) in sorted_entries(&vpath) {
            if !is_dir {
                continue;
            }
            let package = format!("{vname}/{pname}");
            let src = ppath.join("src");
            let root = if src.is_dir() { src } else { ppath };
            for file in walk_files(&root, budget.max_depth, &|n| has_suffix_ci(n, ".php")) {
                let Some(text) = budget.read(&file) else {
                    continue;
                };
                let rel = rel_path(repo_root, &file);
                let decls = extract_php(&text, limits.max_body_bytes);
                out.extend(file_symbols(Ecosystem::Php, "php", &package, &rel, decls));
            }
        }
    }
    out
}

/// TypeScript: every `*.d.ts` / `*.d.mts` / `*.d.cts` under `node_modules/`.
fn collect_node(repo_root: &Path, budget: &mut Budget, limits: &DepLimits) -> Vec<DepSymbol> {
    let root = repo_root.join("node_modules");
    let mut out = Vec::new();
    let is_dts = |n: &str| {
        [".d.ts", ".d.mts", ".d.cts"]
            .iter()
            .any(|s| has_suffix_ci(n, s))
    };
    for file in package_fair(&root, walk_files(&root, budget.max_depth, &is_dts)) {
        let Some(text) = budget.read(&file) else {
            continue;
        };
        let rel = rel_path(repo_root, &file);
        let package = node_package(&rel);
        let decls = extract_ts(&text, limits.max_body_bytes);
        out.extend(file_symbols(
            Ecosystem::Node,
            "typescript",
            &package,
            &rel,
            decls,
        ));
    }
    out
}

/// `files` under `root` (`node_modules/`) in package-fair order: round-robin over packages
/// (one file of every package per round, each package's shallowest files first), so a file
/// budget spent on a few huge packages early in the alphabet (`@sentry/*`, `drizzle-orm`) never
/// starves later ones (`zod`). A `.d.mts` / `.d.cts` twin of a present `.d.ts` is dropped.
fn package_fair(root: &Path, files: Vec<PathBuf>) -> Vec<PathBuf> {
    let all: BTreeSet<String> = files.iter().map(|f| rel_path(root, f)).collect();
    let mut packages: BTreeMap<String, Vec<(usize, String, PathBuf)>> = BTreeMap::new();
    for file in files {
        let rel = rel_path(root, &file);
        let lower = rel.to_ascii_lowercase();
        let twin = [".d.mts", ".d.cts"].iter().any(|ext| {
            lower.ends_with(ext) && all.contains(&format!("{}.d.ts", &rel[..rel.len() - ext.len()]))
        });
        if twin {
            continue;
        }
        let tail_at = rel
            .rfind("node_modules/")
            .map_or(0, |i| i + "node_modules/".len());
        let segments = if rel[tail_at..].starts_with('@') {
            2
        } else {
            1
        };
        let package_end = rel[tail_at..]
            .match_indices('/')
            .nth(segments - 1)
            .map_or(rel.len(), |(i, _)| tail_at + i);
        let depth = rel[package_end..].matches('/').count();
        packages
            .entry(rel[..package_end].to_string())
            .or_default()
            .push((depth, rel, file));
    }
    let mut queues: Vec<std::vec::IntoIter<(usize, String, PathBuf)>> = packages
        .into_values()
        .map(|mut list| {
            list.sort();
            list.into_iter()
        })
        .collect();
    let mut out = Vec::new();
    while !queues.is_empty() {
        queues.retain_mut(|queue| match queue.next() {
            Some((_, _, file)) => {
                out.push(file);
                true
            }
            None => false,
        });
    }
    out
}

/// Package of a `node_modules` path: the segment(s) after the LAST `node_modules/`
/// (`@scope/name` for scoped packages).
pub(super) fn node_package(rel: &str) -> String {
    let tail = rel.rsplit("node_modules/").next().unwrap_or(rel);
    let mut parts = tail.split('/');
    match (parts.next(), parts.next()) {
        (Some(scope), Some(name)) if scope.starts_with('@') => format!("{scope}/{name}"),
        (Some(name), _) => name.to_string(),
        _ => String::new(),
    }
}

/// Python: every `site-packages` directory under `.venv/` (`.pyi` stubs shadow `.py`).
fn collect_python(repo_root: &Path, budget: &mut Budget, limits: &DepLimits) -> Vec<DepSymbol> {
    let venv = repo_root.join(".venv");
    let mut site_dirs = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(venv, 0)];
    while let Some((dir, depth)) = stack.pop() {
        for (name, path, is_dir) in sorted_entries(&dir) {
            if !is_dir {
                continue;
            }
            if name == "site-packages" {
                site_dirs.push(path);
            } else if depth < 4 && !skipped_dir(&name) {
                stack.push((path, depth + 1));
            }
        }
    }
    site_dirs.sort();
    let mut out = Vec::new();
    let is_py = |n: &str| has_suffix_ci(n, ".py") || has_suffix_ci(n, ".pyi");
    for site in site_dirs {
        let files = walk_files(&site, budget.max_depth, &is_py);
        let stubs: BTreeSet<PathBuf> = files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "pyi"))
            .map(|f| f.with_extension("py"))
            .collect();
        for file in files {
            if stubs.contains(&file) {
                continue;
            }
            let Some(text) = budget.read(&file) else {
                continue;
            };
            let module = rel_path(&site, &file);
            let package = module
                .split('/')
                .next()
                .unwrap_or_default()
                .trim_end_matches(".pyi")
                .trim_end_matches(".py")
                .to_string();
            let dotted = python_module(&module);
            let rel = rel_path(repo_root, &file);
            let decls = extract_python(&text, &dotted, limits.max_body_bytes);
            out.extend(file_symbols(
                Ecosystem::Python,
                "python",
                &package,
                &rel,
                decls,
            ));
        }
    }
    out
}

/// Dotted module of a `site-packages`-relative path (`pkg/sub/__init__.pyi` -> `pkg.sub`).
fn python_module(rel: &str) -> String {
    let stem = rel.trim_end_matches(".pyi").trim_end_matches(".py");
    let stem = stem.strip_suffix("/__init__").unwrap_or(stem);
    stem.replace('/', ".")
}
