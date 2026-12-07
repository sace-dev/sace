//! Discovery of ambient module/global augmentations (`declare module`, `declare global`,
//! and ambient `.d.ts` files) scoped to the owning `tsconfig` project of validated targets.

use super::workspace::{MAX_BACKFILL_BYTES, safe_relative_path};
use super::{ValidationOverlay, ValidationSource, ValidationWorkspace, is_declaration_file};
use crate::move_containers::{dir_of, join_and_normalize};
use crate::project::SKIP_DIRS;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Declaration, Statement, TSModuleReference};
use oxc_parser::Parser;
use oxc_span::SourceType;
use sace_model::Snapshot;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

/// Maximum depth when resolving local `tsconfig` `extends` chains.
const MAX_EXTENDS_DEPTH: usize = 8;

/// Maximum total `tsconfig` parses allowed while resolving one project's `extends` graph.
const MAX_EXTENDS_VISITS: usize = 64;

/// Extra transient cache/package directories skipped alongside `crate::project::SKIP_DIRS`.
const EXTRA_SKIP_DIRS: &[&str] = &[
    ".cache",
    ".output",
    ".turbo",
    ".vercel",
    "bower_components",
    "jspm_packages",
];

/// Whether `path` has a TypeScript source or declaration extension.
pub(super) fn is_ts_source(path: &str) -> bool {
    matches!(
        Path::new(path)
            .extension()
            .and_then(std::ffi::OsStr::to_str),
        Some("ts" | "tsx" | "mts" | "cts")
    )
}

/// Whether a TypeScript file at `path` provides ambient module/global augmentations
/// (`declare module`, `declare global`, or ambient `.d.ts` declarations / triple-slash
/// references) that affect other files in the same `tsconfig` program without being imported.
pub(super) fn contains_ambient_augmentation(path: &str, text: &str) -> bool {
    if !is_ts_source(path) {
        return false;
    }
    let declaration_file = is_declaration_file(path);
    if declaration_file {
        let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
        if trimmed.lines().any(|line| {
            line.trim_start()
                .strip_prefix("///")
                .is_some_and(|rest| rest.trim_start().starts_with("<reference"))
        }) {
            return true;
        }
    } else if !(text.contains("declare") && (text.contains("module") || text.contains("global"))) {
        // Fast pre-filter for regular `.ts`/`.tsx` files so non-augmenting sources skip parsing.
        return false;
    }
    let Ok(source_type) = SourceType::from_path(Path::new(path)) else {
        return false;
    };
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, text, source_type).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        return false;
    }
    let has_augmentation = parsed.program.body.iter().any(|statement| match statement {
        Statement::ExportDeclaration(export) => matches!(
            &export.declaration,
            Declaration::TSExternalModuleDeclaration(_) | Declaration::TSGlobalDeclaration(_)
        ),
        _ => matches!(
            statement.as_declaration(),
            Some(Declaration::TSExternalModuleDeclaration(_) | Declaration::TSGlobalDeclaration(_))
        ),
    });
    if has_augmentation {
        return true;
    }
    if !declaration_file || parsed.program.body.is_empty() {
        return false;
    }
    !parsed.program.body.iter().any(|statement| match statement {
        Statement::ImportDeclaration(_)
        | Statement::ExportDeclaration(_)
        | Statement::ExportDefaultDeclaration(_)
        | Statement::ExportNamedDeclaration(_)
        | Statement::ExportFromDeclaration(_)
        | Statement::ExportAllDeclaration(_)
        | Statement::TSNamespaceExportDeclaration(_)
        | Statement::TSExportAssignment(_) => true,
        Statement::TSImportEqualsDeclaration(import) => matches!(
            import.module_reference,
            TSModuleReference::ExternalModuleReference(_)
        ),
        _ => false,
    })
}

/// Strip `//` line comments, `/* ... */` block comments, and trailing commas from JSONC
/// so `tsconfig.json` files can be parsed with `serde_json`.
pub(super) fn strip_jsonc(input: &str) -> String {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let bytes = input.as_bytes();
    let mut no_comments = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < bytes.len() {
        let ch = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            let Some(c) = input[i..].chars().next() else {
                break;
            };
            no_comments.push(c);
            i += c.len_utf8();
            continue;
        }
        if ch == b'"' {
            in_string = true;
            no_comments.push('"');
            i += 1;
            continue;
        }
        if ch == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if ch == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    no_comments.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        let Some(c) = input[i..].chars().next() else {
            break;
        };
        no_comments.push(c);
        i += c.len_utf8();
    }
    let clean_bytes = no_comments.as_bytes();
    let mut out = String::with_capacity(no_comments.len());
    let mut j = 0;
    in_string = false;
    escaped = false;
    while j < clean_bytes.len() {
        let ch = clean_bytes[j];
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            let Some(c) = no_comments[j..].chars().next() else {
                break;
            };
            out.push(c);
            j += c.len_utf8();
            continue;
        }
        if ch == b'"' {
            in_string = true;
            out.push('"');
            j += 1;
            continue;
        }
        if ch == b',' {
            let mut look = j + 1;
            while look < clean_bytes.len() && clean_bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            if matches!(clean_bytes.get(look), Some(b'}' | b']')) {
                j += 1;
                continue;
            }
        }
        let Some(c) = no_comments[j..].chars().next() else {
            break;
        };
        out.push(c);
        j += c.len_utf8();
    }
    out
}

fn segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let m = p.len();
    let n = t.len();
    let mut prev = vec![false; n + 1];
    let mut curr = vec![false; n + 1];
    prev[0] = true;
    for i in 1..=m {
        curr.fill(false);
        if p[i - 1] == '*' {
            curr[0] = prev[0];
        }
        for j in 1..=n {
            curr[j] = match p[i - 1] {
                '*' => prev[j] || curr[j - 1],
                '?' => prev[j - 1],
                ch => prev[j - 1] && ch == t[j - 1],
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

/// Iterative segment-based glob matcher supporting `**`, `*`, and `?` in O(P * S) time.
pub(super) fn glob_matches(pattern: &str, path: &str) -> bool {
    let pattern_parts: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let target_parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let m = pattern_parts.len();
    let n = target_parts.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pattern_parts[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
        for j in 1..=n {
            if pattern_parts[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if dp[i - 1][j - 1] && segment_matches(pattern_parts[i - 1], target_parts[j - 1])
            {
                dp[i][j] = true;
            }
        }
    }
    dp[m][n]
}

fn path_is_within(path: &str, dir: &str) -> bool {
    dir.is_empty()
        || path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

#[derive(Debug, Clone)]
pub(super) struct TsConfigScope {
    pub(super) project_dir: String,
    pub(super) explicit_files: BTreeSet<String>,
    pub(super) include: Vec<String>,
    pub(super) exclude: Vec<String>,
}

pub(super) fn scope_matches_file(scope: &TsConfigScope, path: &str) -> bool {
    if scope.explicit_files.contains(path) {
        return true;
    }
    let mut included = false;
    for pat in &scope.include {
        if glob_matches(pat, path) {
            included = true;
            break;
        }
    }
    if !included {
        return false;
    }
    for pat in &scope.exclude {
        if glob_matches(pat, path) {
            return false;
        }
    }
    true
}

fn scope_excludes_dir(scope: &TsConfigScope, dir: &str) -> bool {
    if dir.is_empty() {
        return false;
    }
    for pattern in &scope.exclude {
        let target = pattern
            .strip_suffix("/**/*")
            .or_else(|| pattern.strip_suffix("/**"))
            .unwrap_or(pattern);
        if glob_matches(target, dir) {
            return true;
        }
    }
    false
}

fn scope_walk_roots(scope: &TsConfigScope) -> Vec<String> {
    let mut roots = BTreeSet::new();
    for pattern in &scope.include {
        let mut parts = Vec::new();
        let segments: Vec<&str> = pattern.split('/').collect();
        for (idx, seg) in segments.iter().enumerate() {
            if seg.contains(['*', '?']) || (idx + 1 == segments.len() && seg.contains('.')) {
                break;
            }
            if !seg.is_empty() {
                parts.push(*seg);
            }
        }
        roots.insert(parts.join("/"));
    }
    let mut minimal: Vec<String> = Vec::new();
    for root in roots {
        let mut covered = false;
        for parent in &minimal {
            if path_is_within(&root, parent) {
                covered = true;
                break;
            }
        }
        if !covered {
            minimal.push(root);
        }
    }
    minimal
}

/// Convert a tsconfig `include`, `exclude`, or `files` entry into a normalized repo-relative path.
fn resolve_tsconfig_entry(
    base_dir: &str,
    config_dir: &str,
    raw: &str,
    expand_dir_glob: bool,
) -> Option<String> {
    let cleaned = raw.replace('\\', "/");
    if cleaned.starts_with('/') || cleaned.contains([':', '\r', '\n', '\0']) {
        return None;
    }
    let normalized = if let Some(rest) = cleaned.strip_prefix("${configDir}") {
        let rest = rest.trim_start_matches('/');
        let expanded = if config_dir.is_empty() {
            rest.to_owned()
        } else if rest.is_empty() {
            config_dir.to_owned()
        } else {
            format!("{config_dir}/{rest}")
        };
        join_and_normalize("", &expanded)?
    } else {
        join_and_normalize(base_dir, &cleaned)?
    };
    if !expand_dir_glob {
        return Some(normalized);
    }
    if normalized.is_empty() {
        return Some("**/*".to_owned());
    }
    let last = normalized.rsplit('/').next().unwrap_or_default();
    if last.contains(['*', '?', '.']) {
        Some(normalized)
    } else {
        Some(format!("{normalized}/**/*"))
    }
}

#[derive(Debug, Default)]
struct ParsedTsConfig {
    files: Option<Vec<String>>,
    include: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
    out_dir: Option<String>,
    references: Vec<String>,
}

struct ExtendsVisitState {
    visiting: BTreeSet<String>,
    remaining: usize,
}

fn read_config_text(
    rel_path: &str,
    configs: &BTreeMap<String, String>,
    repo_root: Option<&Path>,
) -> Option<String> {
    if let Some(text) = configs.get(rel_path) {
        return Some(text.clone());
    }
    let root = repo_root?;
    if !safe_relative_path(Path::new(rel_path)) {
        return None;
    }
    let candidate = root.join(rel_path);
    if !candidate.is_file() {
        return None;
    }
    let canonical = sace_host::canonical_plain(&candidate).ok()?;
    if !canonical.starts_with(root) {
        return None;
    }
    fs::read_to_string(canonical).ok()
}

fn parse_tsconfig_chain(
    config_path: &str,
    root_config_dir: &str,
    configs: &BTreeMap<String, String>,
    repo_root: Option<&Path>,
    depth: usize,
    state: &mut ExtendsVisitState,
) -> Option<ParsedTsConfig> {
    if depth > MAX_EXTENDS_DEPTH
        || state.remaining == 0
        || !state.visiting.insert(config_path.to_owned())
    {
        return None;
    }
    state.remaining -= 1;
    let parsed = (|| {
        let text = read_config_text(config_path, configs, repo_root)?;
        let value: Value = serde_json::from_str(&strip_jsonc(&text)).ok()?;
        let obj = value.as_object()?;
        let config_dir = dir_of(config_path);

        let mut merged = ParsedTsConfig::default();
        if let Some(extends_val) = obj.get("extends") {
            let parents: Vec<&str> = match extends_val {
                Value::String(s) => vec![s.as_str()],
                Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            for parent_spec in parents {
                if state.remaining == 0 {
                    break;
                }
                if !parent_spec.starts_with('.') {
                    continue;
                }
                let Some(base_rel) =
                    resolve_tsconfig_entry(config_dir, root_config_dir, parent_spec, false)
                else {
                    continue;
                };
                let resolved = if read_config_text(&base_rel, configs, repo_root).is_some() {
                    Some(base_rel)
                } else {
                    let with_json = format!("{base_rel}.json");
                    read_config_text(&with_json, configs, repo_root)
                        .is_some()
                        .then_some(with_json)
                };
                if let Some(parent_path) = resolved
                    && let Some(parent) = parse_tsconfig_chain(
                        &parent_path,
                        root_config_dir,
                        configs,
                        repo_root,
                        depth + 1,
                        state,
                    )
                {
                    if parent.files.is_some() {
                        merged.files = parent.files;
                    }
                    if parent.include.is_some() {
                        merged.include = parent.include;
                    }
                    if parent.exclude.is_some() {
                        merged.exclude = parent.exclude;
                    }
                    if parent.out_dir.is_some() {
                        merged.out_dir = parent.out_dir;
                    }
                }
            }
        }

        if let Some(files) = obj.get("files").and_then(Value::as_array) {
            merged.files = Some(
                files
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|item| {
                        resolve_tsconfig_entry(config_dir, root_config_dir, item, false)
                    })
                    .collect(),
            );
        }
        if let Some(include) = obj.get("include").and_then(Value::as_array) {
            merged.include = Some(
                include
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|item| {
                        resolve_tsconfig_entry(config_dir, root_config_dir, item, true)
                    })
                    .collect(),
            );
        }
        if let Some(exclude) = obj.get("exclude").and_then(Value::as_array) {
            merged.exclude = Some(
                exclude
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|item| {
                        resolve_tsconfig_entry(config_dir, root_config_dir, item, true)
                    })
                    .collect(),
            );
        }
        if let Some(out_dir) = obj
            .get("compilerOptions")
            .and_then(|co| co.get("outDir"))
            .and_then(Value::as_str)
            && let Some(pat) = resolve_tsconfig_entry(config_dir, root_config_dir, out_dir, true)
        {
            merged.out_dir = Some(pat);
        }
        if let Some(refs) = obj.get("references").and_then(Value::as_array) {
            merged.references = refs
                .iter()
                .filter_map(|entry| entry.get("path").and_then(Value::as_str))
                .filter_map(|raw| {
                    let rel = resolve_tsconfig_entry(config_dir, root_config_dir, raw, false)?;
                    if read_config_text(&rel, configs, repo_root).is_some() {
                        return Some(rel);
                    }
                    let nested = if rel.is_empty() {
                        "tsconfig.json".to_owned()
                    } else {
                        format!("{rel}/tsconfig.json")
                    };
                    read_config_text(&nested, configs, repo_root)
                        .is_some()
                        .then_some(nested)
                })
                .collect();
        }
        Some(merged)
    })();
    state.visiting.remove(config_path);
    parsed
}

fn scope_from_parsed(project_dir: &str, parsed: ParsedTsConfig) -> TsConfigScope {
    let explicit_files: BTreeSet<String> = parsed
        .files
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let include = match (parsed.include, parsed.files) {
        (Some(inc), _) => inc,
        (None, Some(_)) => Vec::new(),
        (None, None) => {
            if project_dir.is_empty() {
                vec!["**/*".to_owned()]
            } else {
                vec![format!("{project_dir}/**/*")]
            }
        }
    };
    let mut exclude = parsed.exclude.unwrap_or_else(|| {
        let mut defaults = Vec::new();
        for dir in ["node_modules", "bower_components", "jspm_packages"] {
            if let Some(pat) = resolve_tsconfig_entry(project_dir, project_dir, dir, true) {
                defaults.push(pat);
            }
        }
        if let Some(out_dir) = parsed.out_dir {
            defaults.push(out_dir);
        }
        defaults
    });
    exclude.sort();
    exclude.dedup();
    TsConfigScope {
        project_dir: project_dir.to_owned(),
        explicit_files,
        include,
        exclude,
    }
}

/// Resolve the effective `TsConfigScope`(s) for `project`, handling `extends` and
/// solution-style `tsconfig.json` `references`.
pub(super) fn resolve_tsconfig_scopes(
    project: Option<&str>,
    project_targets: &[&str],
    configs: &BTreeMap<String, String>,
    repo_root: Option<&Path>,
) -> Vec<TsConfigScope> {
    let Some(project_path) = project else {
        let mut dirs = BTreeSet::new();
        for target in project_targets {
            let pkg_dir = Path::new(target)
                .ancestors()
                .skip(1)
                .find_map(|ancestor| {
                    let candidate = ancestor
                        .join("package.json")
                        .to_string_lossy()
                        .replace('\\', "/");
                    configs
                        .contains_key(&candidate)
                        .then(|| ancestor.to_string_lossy().replace('\\', "/"))
                })
                .unwrap_or_else(|| dir_of(target).to_owned());
            dirs.insert(pkg_dir);
        }
        return dirs
            .into_iter()
            .map(|dir| scope_from_parsed(&dir, ParsedTsConfig::default()))
            .collect();
    };
    let project_dir = dir_of(project_path);
    let mut state = ExtendsVisitState {
        visiting: BTreeSet::new(),
        remaining: MAX_EXTENDS_VISITS,
    };
    let Some(parsed) =
        parse_tsconfig_chain(project_path, project_dir, configs, repo_root, 0, &mut state)
    else {
        return vec![scope_from_parsed(project_dir, ParsedTsConfig::default())];
    };
    let is_solution = parsed.include.is_none()
        && parsed.files.as_ref().is_some_and(Vec::is_empty)
        && !parsed.references.is_empty();
    if is_solution {
        let mut referenced_scopes = Vec::new();
        for ref_config in &parsed.references {
            let ref_dir = dir_of(ref_config);
            let mut ref_state = ExtendsVisitState {
                visiting: BTreeSet::new(),
                remaining: MAX_EXTENDS_VISITS,
            };
            if let Some(ref_parsed) =
                parse_tsconfig_chain(ref_config, ref_dir, configs, repo_root, 0, &mut ref_state)
            {
                referenced_scopes.push(scope_from_parsed(ref_dir, ref_parsed));
            }
        }
        let matching: Vec<TsConfigScope> = referenced_scopes
            .iter()
            .filter(|scope| {
                project_targets
                    .iter()
                    .any(|target| scope_matches_file(scope, target))
            })
            .cloned()
            .collect();
        if !matching.is_empty() {
            return matching;
        }
        let same_dir: Vec<TsConfigScope> = referenced_scopes
            .into_iter()
            .filter(|scope| scope.project_dir == project_dir)
            .collect();
        if !same_dir.is_empty() {
            return same_dir;
        }
    }
    vec![scope_from_parsed(project_dir, parsed)]
}

fn dir_has_tsconfig(
    dir: &str,
    configs: &BTreeMap<String, String>,
    repo_root: Option<&Path>,
) -> bool {
    ["tsconfig.json", "jsconfig.json"].into_iter().any(|name| {
        let candidate = if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{dir}/{name}")
        };
        configs.contains_key(&candidate)
            || repo_root.is_some_and(|root| root.join(&candidate).is_file())
    })
}

fn owning_project_of(
    path: &str,
    configs: &BTreeMap<String, String>,
    repo_root: Option<&Path>,
) -> Option<String> {
    Path::new(path).ancestors().skip(1).find_map(|directory| {
        let dir_str = directory.to_string_lossy().replace('\\', "/");
        ["tsconfig.json", "jsconfig.json"]
            .into_iter()
            .find_map(|name| {
                let candidate = if dir_str.is_empty() {
                    name.to_owned()
                } else {
                    format!("{dir_str}/{name}")
                };
                let exists = configs.contains_key(&candidate)
                    || repo_root.is_some_and(|root| root.join(&candidate).is_file());
                exists.then_some(candidate)
            })
    })
}

fn walk_scope_dir(
    root: &Path,
    configs: &BTreeMap<String, String>,
    scope: &TsConfigScope,
    walk_roots: &[String],
    rel_dir: &str,
    abs_dir: &Path,
    out: &mut BTreeSet<String>,
) -> io::Result<()> {
    let entries = match fs::read_dir(abs_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let rel = if rel_dir.is_empty() {
            name.clone()
        } else {
            format!("{rel_dir}/{name}")
        };
        if !safe_relative_path(Path::new(&rel)) {
            continue;
        }
        if file_type.is_dir() {
            let mut explicit_root = false;
            for r in walk_roots {
                if path_is_within(r, &rel) {
                    explicit_root = true;
                    break;
                }
            }
            let skip_built_in = matches!(name.as_str(), ".git" | "node_modules")
                || ((SKIP_DIRS.contains(&name.as_str())
                    || EXTRA_SKIP_DIRS.contains(&name.as_str()))
                    && !explicit_root);
            if skip_built_in
                || scope_excludes_dir(scope, &rel)
                || (rel != scope.project_dir && dir_has_tsconfig(&rel, configs, Some(root)))
            {
                continue;
            }
            walk_scope_dir(root, configs, scope, walk_roots, &rel, &entry.path(), out)?;
        } else if file_type.is_file() && is_ts_source(&rel) && scope_matches_file(scope, &rel) {
            out.insert(rel);
        }
    }
    Ok(())
}

fn is_confined_real_dir(root: &Path, walk_root: &str) -> bool {
    let Ok(canonical_root) = sace_host::canonical_plain(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    for segment in walk_root.split('/').filter(|s| !s.is_empty()) {
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
            _ => return false,
        }
    }
    sace_host::canonical_plain(&current)
        .is_ok_and(|canonical| canonical.starts_with(&canonical_root))
}

// @sace-calls is_confined_real_dir
fn collect_scope_candidates(
    root: &Path,
    configs: &BTreeMap<String, String>,
    scope: &TsConfigScope,
    walk_roots: &[String],
    out: &mut BTreeSet<String>,
) -> io::Result<()> {
    for explicit in &scope.explicit_files {
        if is_ts_source(explicit) && safe_relative_path(Path::new(explicit)) {
            out.insert(explicit.clone());
        }
    }
    for walk_root in walk_roots {
        if !walk_root.is_empty() && !safe_relative_path(Path::new(walk_root)) {
            continue;
        }
        let dir_path = if walk_root.is_empty() {
            root.to_path_buf()
        } else {
            if !is_confined_real_dir(root, walk_root) {
                continue;
            }
            root.join(walk_root)
        };
        if dir_path.is_dir() {
            walk_scope_dir(root, configs, scope, walk_roots, walk_root, &dir_path, out)?;
        }
    }
    Ok(())
}

fn inspect_disk_candidate(
    root: &Path,
    snapshot: &Snapshot,
    overlay: &ValidationOverlay,
    untracked: &BTreeSet<String>,
    path: &str,
) -> Option<(String, ValidationSource)> {
    if overlay.sources.contains_key(path)
        || overlay.deleted.contains(path)
        || (untracked.contains(path) && !is_declaration_file(path))
    {
        return None;
    }
    let abs = root.join(path);
    let metadata = fs::metadata(&abs).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BACKFILL_BYTES {
        return None;
    }
    let canonical = sace_host::canonical_plain(&abs).ok()?;
    if !canonical.starts_with(root) {
        return None;
    }
    let text = fs::read_to_string(canonical).ok()?;
    if !contains_ambient_augmentation(path, &text) {
        return None;
    }
    // Guard against resurrecting a moved or deleted file whose symbols live elsewhere in `snapshot`.
    if let Some(source_type) = crate::project::source_type(path) {
        let (_, symbols) = crate::project::build_file(path, &text, source_type);
        if symbols
            .iter()
            .any(|symbol| snapshot.symbols.contains_key(&symbol.symbol_id))
        {
            return None;
        }
    }
    let source = ValidationSource {
        text,
        checkout: true,
        ..ValidationSource::default()
    };
    Some((path.to_owned(), source))
}

/// Discover ambient augmentation files (`declare module`, `declare global`, ambient `.d.ts`)
/// belonging to each tsconfig project in `projects`, reading staged versions from `overlay`
/// first and backfilling unchanged project files from `workspace.repo_root` when present.
pub(super) fn collect_project_ambient_sources(
    workspace: &ValidationWorkspace<'_>,
    snapshot: &Snapshot,
    overlay: &mut ValidationOverlay,
    projects: &BTreeMap<Option<String>, Vec<&str>>,
    untracked: &BTreeSet<String>,
) -> io::Result<BTreeMap<Option<String>, Vec<String>>> {
    let canonical_root = workspace
        .repo_root
        .filter(|root| root.is_dir())
        .map(sace_host::canonical_plain)
        .transpose()?;
    let explicit_project = workspace.project.is_some();
    let mut result = BTreeMap::<Option<String>, Vec<String>>::new();
    let mut disk_copies = BTreeMap::<String, ValidationSource>::new();

    for (project, targets) in projects {
        let scopes = resolve_tsconfig_scopes(
            project.as_deref(),
            targets,
            &overlay.configs,
            canonical_root.as_deref(),
        );
        let target_set: BTreeSet<&str> = targets.iter().copied().collect();
        let mut found = BTreeSet::<String>::new();

        // 1. Ambient files already present in the projected SACE snapshot overlay.
        for (path, file) in &overlay.sources {
            if target_set.contains(path.as_str()) || !is_ts_source(path) {
                continue;
            }
            if !scopes.iter().any(|scope| scope_matches_file(scope, path)) {
                continue;
            }
            if !explicit_project
                && owning_project_of(path, &overlay.configs, canonical_root.as_deref()) != *project
            {
                continue;
            }
            if contains_ambient_augmentation(path, &file.text) {
                found.insert(path.clone());
            }
        }

        // 2. Unchanged ambient files on disk inside this tsconfig project's scope.
        if let Some(root) = canonical_root.as_deref() {
            let mut candidates = BTreeSet::new();
            for scope in &scopes {
                let walk_roots = scope_walk_roots(scope);
                collect_scope_candidates(
                    root,
                    &overlay.configs,
                    scope,
                    &walk_roots,
                    &mut candidates,
                )?;
            }
            candidates.retain(|path| {
                !target_set.contains(path.as_str())
                    && !overlay.sources.contains_key(path)
                    && !overlay.deleted.contains(path)
            });
            if !candidates.is_empty() {
                let list: Vec<String> = candidates.into_iter().collect();
                // @sace-calls inspect_disk_candidate
                let inspected = sace_host::parallel_try_map(&list, |path| {
                    Ok::<_, String>(inspect_disk_candidate(
                        root, snapshot, overlay, untracked, path,
                    ))
                })
                .map_err(io::Error::other)?;
                for (path, source) in inspected.into_iter().flatten() {
                    found.insert(path.clone());
                    disk_copies.entry(path).or_insert(source);
                }
            }
        }

        if !found.is_empty() {
            result.insert(project.clone(), found.into_iter().collect());
        }
    }

    overlay.sources.extend(disk_copies);
    Ok(result)
}

#[cfg(test)]
mod tests;
