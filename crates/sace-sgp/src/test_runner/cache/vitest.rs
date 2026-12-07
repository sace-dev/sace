//! Vitest / monorepo CLI parsing, `--config` chain resolution, target matching, and
//! `node_modules/.bin` `PATH` injection for SACE's test result cache.

use super::{ToolchainVersionCache, child_path_var};
use crate::test_runner::TestRunSpec;
use sace_model::{Container, ContainerId, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

const MAX_CONFIG_CHAIN_FILES: usize = 64;

/// Prepend `<repo_root>/node_modules/.bin` (and any nearest package `node_modules/.bin` when
/// `--config`, `cwd`, or a target path lives inside a subpackage) to `PATH` for JS/TS commands.
// @sace-calls is_js_ts_command
// @sace-calls collect_js_bin_dirs
// @sace-calls collect_ancestor_bin_dirs
// @sace-calls upsert_path_env
pub(crate) fn with_js_bin_path(mut spec: TestRunSpec, repo_root: Option<&Path>) -> TestRunSpec {
    let Some(root) = repo_root else {
        return spec;
    };
    if !is_js_ts_command(&spec.command) {
        return spec;
    }
    let bins = collect_js_bin_dirs(&spec, root);
    if bins.is_empty() {
        return spec;
    }
    upsert_path_env(&mut spec, &bins);
    spec
}

pub(crate) fn is_js_ts_command(command: &str) -> bool {
    let name = ToolchainVersionCache::program_basename(command);
    if matches!(
        name.as_str(),
        "node"
            | "npm"
            | "npx"
            | "pnpm"
            | "pnpx"
            | "yarn"
            | "bun"
            | "bunx"
            | "deno"
            | "vitest"
            | "jest"
            | "mocha"
            | "tsx"
            | "tsc"
            | "tsgo"
            | "ava"
            | "playwright"
            | "cypress"
    ) {
        return true;
    }
    if command.replace('\\', "/").contains("node_modules/.bin/") {
        return true;
    }
    Path::new(command)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "js" | "mjs" | "cjs" | "ts" | "mts" | "cts"
            )
        })
}

fn collect_js_bin_dirs(spec: &TestRunSpec, root: &Path) -> Vec<PathBuf> {
    let mut bins: Vec<PathBuf> = Vec::new();
    let mut push_if_dir = |candidate: PathBuf| {
        if candidate.is_dir() && !bins.contains(&candidate) {
            bins.push(candidate);
        }
    };
    if let Some(deps_ws) = spec.deps_workspace.as_deref() {
        push_if_dir(deps_ws.join("node_modules").join(".bin"));
    }
    if let Some(cwd) = spec.cwd.as_deref() {
        collect_ancestor_bin_dirs(root, cwd, &mut push_if_dir);
    }
    let mut i = 0usize;
    while i < spec.args.len() {
        let arg = spec.args[i].as_str();
        if matches!(arg, "--config" | "-c") {
            if let Some(val) = spec.args.get(i + 1) {
                collect_ancestor_bin_dirs(root, val, &mut push_if_dir);
            }
            i += 2;
            continue;
        }
        if let Some(val) = arg
            .strip_prefix("--config=")
            .or_else(|| arg.strip_prefix("-c="))
        {
            collect_ancestor_bin_dirs(root, val, &mut push_if_dir);
        } else if !arg.starts_with('-') && (arg.contains('/') || arg.contains('.')) {
            collect_ancestor_bin_dirs(root, arg, &mut push_if_dir);
        }
        i += 1;
    }
    push_if_dir(root.join("node_modules").join(".bin"));
    bins
}

fn collect_ancestor_bin_dirs(root: &Path, raw_rel: &str, push_if_dir: &mut impl FnMut(PathBuf)) {
    let Ok(trimmed) = normalize_relative_path(raw_rel) else {
        return;
    };
    for ancestor in Path::new(&trimmed).ancestors() {
        let candidate = if ancestor.as_os_str().is_empty() {
            root.join("node_modules").join(".bin")
        } else {
            root.join(ancestor).join("node_modules").join(".bin")
        };
        push_if_dir(candidate);
    }
}

fn upsert_path_env(spec: &mut TestRunSpec, bins: &[PathBuf]) {
    let mut merged: Vec<PathBuf> = bins.to_vec();
    if let Some(existing) = child_path_var(spec) {
        for entry in std::env::split_paths(&existing) {
            if !entry.as_os_str().is_empty() && !merged.contains(&entry) {
                merged.push(entry);
            }
        }
    }
    let Ok(joined) = std::env::join_paths(&merged) else {
        return;
    };
    let joined_str = joined.to_string_lossy().into_owned();
    if let Some((_, val)) = spec
        .env
        .iter_mut()
        .rev()
        .find(|(k, _)| k == "PATH" || (cfg!(windows) && k.eq_ignore_ascii_case("PATH")))
    {
        *val = joined_str;
    } else {
        spec.env.push(("PATH".to_string(), joined_str));
    }
}

pub(super) fn normalize_relative_path(raw: &str) -> Result<String, ()> {
    let trimmed = raw.strip_prefix("./").unwrap_or(raw).trim_end_matches('/');
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.split('/').any(|seg| seg == ".." || seg == ".")
    {
        return Err(());
    }
    Ok(trimmed.to_string())
}

// @sace-calls extract_node_vitest_args
pub(super) fn extract_vitest_args<'a>(
    name: &str,
    args: &'a [String],
) -> Result<Option<&'a [String]>, String> {
    if name == "vitest" {
        return Ok(Some(args));
    }
    if name == "npx" {
        let mut i = 0usize;
        while let Some(arg) = args.get(i).map(String::as_str) {
            if matches!(
                arg,
                "-y" | "--yes" | "--no" | "--no-install" | "-q" | "--quiet"
            ) {
                i += 1;
            } else {
                break;
            }
        }
        return Ok((args.get(i).map(String::as_str) == Some("vitest")).then_some(&args[i + 1..]));
    }
    if name == "pnpm" {
        if args.first().map(String::as_str) == Some("vitest") {
            return Ok(Some(&args[1..]));
        }
        if args.first().map(String::as_str) == Some("exec")
            && args.get(1).map(String::as_str) == Some("vitest")
        {
            return Ok(Some(&args[2..]));
        }
        return Ok(None);
    }
    if name == "node" {
        return extract_node_vitest_args(args);
    }
    Ok(None)
}

fn extract_node_vitest_args(args: &[String]) -> Result<Option<&[String]>, String> {
    let value_flags = "--conditions -C --input-type --title --heapsnapshot-near-heap-limit";
    let blocked = "-e --eval -p --print -r --require --import --loader \
        --experimental-loader --env-file --env-file-if-exists";
    let blocked_pfx = "-r --eval= --print= --require= --import= --loader= \
        --experimental-loader= --env-file= --env-file-if-exists=";
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if blocked.split_ascii_whitespace().any(|f| f == arg)
            || blocked_pfx
                .split_ascii_whitespace()
                .any(|p| arg.starts_with(p))
        {
            return Err(format!("blocked_flag:{arg}"));
        }
        if arg == "--" {
            return Ok(None);
        }
        if value_flags.split_ascii_whitespace().any(|f| f == arg) {
            if i + 1 >= args.len() {
                return Err(format!("missing_flag_value:{arg}"));
            }
            i += 2;
        } else if arg.starts_with('-') {
            i += 1;
        } else {
            let norm = arg.replace('\\', "/");
            let is_vitest = norm == "vitest.mjs"
                || norm.ends_with("/vitest.mjs")
                || norm.ends_with("/vitest/bin/vitest.js")
                || norm.ends_with("/node_modules/.bin/vitest");
            return Ok(is_vitest.then_some(&args[i + 1..]));
        }
    }
    Ok(None)
}

// @sace-calls normalize_relative_path
pub(super) fn parse_vitest_args(rest: &[String]) -> Result<(Vec<String>, Vec<String>), String> {
    let start = match rest.first().map(String::as_str) {
        Some("run") => 1,
        Some(sub @ ("watch" | "dev" | "bench" | "typecheck" | "related" | "list" | "init")) => {
            return Err(format!("blocked_flag:{sub}"));
        }
        _ => 0,
    };
    let value_flags = "-t --testNamePattern --reporter --project --pool --maxWorkers \
        --minWorkers --testTimeout --environment --outputFile --bail --retry --sequence.seed";
    let blocked = "-r --root --setupFiles --setup-files --dir";
    let blocked_pfx = "-r --root= --setupFiles= --setup-files= --dir=";
    let mut raw_targets = Vec::new();
    let mut config_paths = Vec::new();
    let mut i = start;
    while i < rest.len() {
        let arg = rest[i].as_str();
        if arg == "--" {
            break;
        }
        if blocked.split_ascii_whitespace().any(|f| f == arg)
            || blocked_pfx
                .split_ascii_whitespace()
                .any(|p| arg.starts_with(p))
        {
            return Err(format!("blocked_flag:{arg}"));
        }
        if arg == "--config" || arg == "-c" {
            let Some(val) = rest.get(i + 1) else {
                return Err(format!("missing_config:{arg}"));
            };
            config_paths
                .push(normalize_relative_path(val).map_err(|()| format!("invalid_config:{val}"))?);
            i += 2;
        } else if let Some(val) = arg
            .strip_prefix("--config=")
            .or_else(|| arg.strip_prefix("-c="))
            .or_else(|| arg.strip_prefix("-c").filter(|s| !s.is_empty()))
        {
            config_paths
                .push(normalize_relative_path(val).map_err(|()| format!("invalid_config:{val}"))?);
            i += 1;
        } else if value_flags.split_ascii_whitespace().any(|f| f == arg) {
            if i + 1 >= rest.len() {
                return Err(format!("missing_flag_value:{arg}"));
            }
            i += 2;
        } else if arg.starts_with('-') {
            i += 1;
        } else {
            raw_targets.push(arg.to_string());
            i += 1;
        }
    }
    if raw_targets.is_empty() {
        return Err("no_scoped_target".to_string());
    }
    let mut targets = BTreeSet::new();
    for raw in raw_targets {
        targets
            .insert(normalize_relative_path(&raw).map_err(|()| format!("invalid_target:{raw}"))?);
    }
    Ok((targets.into_iter().collect(), config_paths))
}

pub(super) fn container_text(snapshot: &Snapshot, container: &Container) -> Option<String> {
    let mut members: Vec<&SymbolVersion> = Vec::with_capacity(container.members.len());
    for id in &container.members {
        let symbol = snapshot.symbols.get(id)?;
        if symbol.alive && symbol.parent_id.is_none() {
            members.push(symbol);
        }
    }
    members.sort_by(|a, b| {
        a.order_rank
            .cmp(&b.order_rank)
            .then_with(|| a.symbol_id.cmp(&b.symbol_id))
    });
    let mut text = String::new();
    for symbol in members {
        text.push_str(&symbol.body);
        text.push('\n');
    }
    Some(text)
}

pub(super) type ConfigChain = (BTreeSet<ContainerId>, Vec<(String, String)>);

// @sace-calls container_text
// @sace-calls extract_relative_config_refs
// @sace-calls resolve_relative_config_ref
pub(super) fn resolve_config_chain(
    snapshot: &Snapshot,
    repo_root: Option<&Path>,
    config_paths: &[String],
) -> Result<ConfigChain, String> {
    let mut by_path: BTreeMap<&str, &Container> = BTreeMap::new();
    for ctr in snapshot.containers.values() {
        let norm = ctr.path_meta.strip_prefix("./").unwrap_or(&ctr.path_meta);
        by_path.insert(norm, ctr);
    }
    let mut visited = BTreeSet::new();
    let mut queue: VecDeque<String> = config_paths.iter().cloned().collect();
    let mut config_containers = BTreeSet::new();
    let mut disk_files = Vec::new();

    while let Some(rel_path) = queue.pop_front() {
        if !visited.insert(rel_path.clone()) {
            continue;
        }
        if visited.len() > MAX_CONFIG_CHAIN_FILES {
            return Err(format!("config_chain_too_deep:{rel_path}"));
        }
        let text = if let Some(ctr) = by_path.get(rel_path.as_str()) {
            config_containers.insert(ctr.container_id.clone());
            let from_snap = container_text(snapshot, ctr).unwrap_or_default();
            if !from_snap.is_empty() {
                from_snap
            } else if let Some(root) = repo_root
                && let Ok(bytes) = std::fs::read(root.join(&rel_path))
            {
                disk_files.push((rel_path.clone(), sace_model::sha256_hex(&bytes)));
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                String::new()
            }
        } else if let Some(root) = repo_root
            && root.join(&rel_path).is_file()
            && let Ok(bytes) = std::fs::read(root.join(&rel_path))
        {
            disk_files.push((rel_path.clone(), sace_model::sha256_hex(&bytes)));
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            return Err(format!("missing_config:{rel_path}"));
        };

        let base_dir = rel_path.rsplit_once('/').map_or("", |(d, _)| d);
        for rel_ref in extract_relative_config_refs(&text) {
            let resolved = resolve_relative_config_ref(base_dir, &rel_ref, &by_path, repo_root)
                .ok_or_else(|| format!("missing_config:{rel_ref}"))?;
            if !visited.contains(&resolved) {
                queue.push_back(resolved);
            }
        }
    }
    Ok((config_containers, disk_files))
}

pub(super) fn resolve_relative_config_ref(
    base_dir: &str,
    spec: &str,
    by_path: &BTreeMap<&str, &Container>,
    repo_root: Option<&Path>,
) -> Option<String> {
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').collect()
    };
    for seg in spec.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    let base = parts.join("/");
    if base.is_empty() {
        return None;
    }
    let mut candidates = vec![base.clone()];
    // TypeScript's ESM convention: `./x.js` names the source `./x.ts`.
    for (written, sources) in [
        (".js", &[".ts", ".tsx"][..]),
        (".mjs", &[".mts"]),
        (".jsx", &[".tsx"]),
    ] {
        if let Some(stem) = base.strip_suffix(written) {
            candidates.extend(sources.iter().map(|ext| format!("{stem}{ext}")));
        }
    }
    for suffix in [
        ".ts",
        ".tsx",
        ".jsx",
        ".mts",
        ".cts",
        ".js",
        ".mjs",
        ".cjs",
        ".json",
        "/index.ts",
        "/index.tsx",
        "/index.mts",
        "/index.js",
        "/index.mjs",
        "/index.json",
    ] {
        candidates.push(format!("{base}{suffix}"));
    }
    candidates.into_iter().find(|cand| {
        by_path.contains_key(cand.as_str())
            || repo_root.is_some_and(|root| root.join(cand).is_file())
    })
}

// @sace-calls strip_js_comments_preserving_strings
// @sace-calls quoted_literal_byte_len
// @sace-calls word_at
// @sace-calls scan_quoted_after_ws
// @sace-calls collect_string_or_array
// @sace-calls push_if_relative
fn extract_relative_config_refs(text: &str) -> Vec<String> {
    let stripped = strip_js_comments_preserving_strings(text);
    let bytes = stripped.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                i += quoted_literal_byte_len(&stripped[i..]);
            }
            _ if word_at(&stripped, i, "from") => {
                i += 4;
                if let Some((lit, used)) = scan_quoted_after_ws(&stripped[i..]) {
                    push_if_relative(&mut out, lit);
                    i += used;
                }
            }
            _ if word_at(&stripped, i, "import") || word_at(&stripped, i, "require") => {
                let kw_len = if word_at(&stripped, i, "import") {
                    6
                } else {
                    7
                };
                i += kw_len;
                let rest = &stripped[i..];
                let trimmed = rest.trim_start();
                let ws = rest.len() - trimmed.len();
                let inner = trimmed.strip_prefix('(').unwrap_or(trimmed);
                let paren = trimmed.len() - inner.len();
                if let Some((lit, used)) = scan_quoted_after_ws(inner) {
                    push_if_relative(&mut out, lit);
                    i += ws + paren + used;
                }
            }
            _ if word_at(&stripped, i, "extends")
                || word_at(&stripped, i, "setupFiles")
                || word_at(&stripped, i, "globalSetup") =>
            {
                let kw_len = if word_at(&stripped, i, "extends") {
                    7
                } else if word_at(&stripped, i, "setupFiles") {
                    10
                } else {
                    11
                };
                let after_kw = &stripped[i + kw_len..];
                let trimmed = after_kw.trim_start();
                if let Some(after_colon) = trimmed.strip_prefix(':') {
                    let used = collect_string_or_array(after_colon, &mut out);
                    i += kw_len + (after_kw.len() - trimmed.len()) + 1 + used;
                } else {
                    i += kw_len;
                }
            }
            _ => {
                i += stripped[i..].chars().next().map_or(1, char::len_utf8);
            }
        }
    }
    out
}

pub(super) fn strip_js_comments_preserving_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if matches!(ch, '\'' | '"' | '`') {
            let len = quoted_literal_byte_len(&text[idx..]);
            let end = idx + len;
            out.push_str(&text[idx..end]);
            while let Some(&(next_idx, _)) = chars.peek() {
                if next_idx >= end {
                    break;
                }
                chars.next();
            }
            continue;
        }
        if ch == '/'
            && let Some(&(_, next_ch)) = chars.peek()
        {
            if !matches!(next_ch, '/' | '*')
                && let Some(len) = regex_literal_len(&out, &text[idx..])
            {
                out.push_str(&text[idx..idx + len]);
                while chars.next_if(|&(next, _)| next < idx + len).is_some() {}
                continue;
            }
            if next_ch == '/' {
                chars.next();
                for (_, c) in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                        break;
                    }
                }
                continue;
            }
            if next_ch == '*' {
                chars.next();
                while let Some((_, c)) = chars.next() {
                    if c == '*' && chars.peek().is_some_and(|&(_, nc)| nc == '/') {
                        chars.next();
                        out.push(' ');
                        break;
                    }
                }
                continue;
            }
        }
        out.push(ch);
    }
    out
}

pub(super) fn quoted_literal_byte_len(s: &str) -> usize {
    let mut chars = s.char_indices();
    let Some((_, quote)) = chars.next() else {
        return 0;
    };
    let mut escaped = false;
    for (idx, ch) in chars {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return idx + ch.len_utf8();
        } else if ch == '\n' && quote != '`' {
            // Not a string (JSX text such as `don't`): nothing after it is swallowed.
            return quote.len_utf8();
        }
    }
    s.len()
}

/// Length of the regular-expression literal `rest` starts with, after `before`; `None` when
/// its `/` divides or nothing closes it on the line. Its quotes open no string.
pub(super) fn regex_literal_len(before: &str, rest: &str) -> Option<usize> {
    if rest.starts_with("//") || rest.starts_with("/*") || !regex_may_follow(before.trim_end()) {
        return None;
    }
    let (mut escaped, mut class) = (false, false);
    for (index, ch) in rest.char_indices().skip(1) {
        match ch {
            '\n' => return None,
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '[' => class = true,
            ']' => class = false,
            '/' if !class => {
                // Only flags may touch a literal: in `x! / 2; load('./y')` the `/` of the
                // path does not close one.
                let after = rest[index + 1..].trim_start_matches(|c| "dgimsuvy".contains(c));
                let touches = |c: char| c.is_ascii_alphanumeric() || "_$'\"`".contains(c);
                return (!after.starts_with(touches)).then_some(index + 1);
            }
            _ => {}
        }
    }
    None
}

/// Whether a `/` after `before` starts a regular expression: after an operator, an opening
/// bracket or a keyword, never after a value. `<` and `}` are left out: JSX closes tags there.
fn regex_may_follow(before: &str) -> bool {
    let name = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let Some(last) = before.chars().next_back() else {
        return true;
    };
    match last {
        // `i++ / 2` and the TypeScript `value! / 2` divide.
        '+' | '-' => !before.ends_with("++") && !before.ends_with("--"),
        '!' => !before[..before.len() - 1].ends_with(|c| name(c) || c == ')' || c == ']'),
        '>' => before.ends_with("=>"),
        '(' | ',' | '=' | ':' | '[' | '&' | '|' | '?' | '{' | ';' | '*' | '%' | '~' | '^' => true,
        _ => {
            let word = before.rsplit(|c: char| !name(c) && c != '.').next();
            "return typeof case delete void throw new in of else do yield await instanceof"
                .split(' ')
                .any(|keyword| word == Some(keyword))
        }
    }
}

pub(super) fn word_at(s: &str, idx: usize, word: &str) -> bool {
    if !s[idx..].starts_with(word) {
        return false;
    }
    let before_ok = idx == 0
        || !s[..idx]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    let after = idx + word.len();
    let after_ok = after == s.len()
        || !s[after..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    before_ok && after_ok
}

pub(super) fn scan_quoted_after_ws(s: &str) -> Option<(&str, usize)> {
    let trimmed = s.trim_start();
    let ws = s.len() - trimmed.len();
    let quote = trimmed.chars().next()?;
    if !matches!(quote, '\'' | '"' | '`') {
        return None;
    }
    let total = quoted_literal_byte_len(trimmed);
    if total < 2 || !trimmed[..total].ends_with(quote) {
        return None;
    }
    Some((&trimmed[1..total - quote.len_utf8()], ws + total))
}

fn collect_string_or_array(s: &str, out: &mut Vec<String>) -> usize {
    if let Some((lit, used)) = scan_quoted_after_ws(s) {
        push_if_relative(out, lit);
        return used;
    }
    let trimmed = s.trim_start();
    let ws = s.len() - trimmed.len();
    if !trimmed.starts_with('[') {
        return 0;
    }
    let mut pos = 1usize;
    while pos < trimmed.len() {
        let rest = &trimmed[pos..];
        let inner = rest.trim_start();
        pos += rest.len() - inner.len();
        if inner.starts_with(']') {
            return ws + pos + 1;
        }
        if let Some((lit, used)) = scan_quoted_after_ws(inner) {
            push_if_relative(out, lit);
            pos += used;
        } else if let Some(ch) = inner.chars().next() {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    ws + pos
}

fn push_if_relative(out: &mut Vec<String>, lit: &str) {
    if lit.starts_with("./") || lit.starts_with("../") {
        out.push(lit.to_string());
    }
}

// @sace-calls match_vitest_dir_containers
pub(super) fn match_vitest_containers(
    snapshot: &Snapshot,
    target: &str,
    config_paths: &[String],
) -> Result<Vec<ContainerId>, String> {
    fn norm(raw: &str) -> &str {
        raw.strip_prefix("./").unwrap_or(raw)
    }
    let needle = target.to_ascii_lowercase();

    // 1. Repo-relative exact match (must not collide via Vitest substring filtering).
    let exact: Vec<ContainerId> = snapshot
        .containers
        .values()
        .filter(|c| norm(&c.path_meta) == target)
        .map(|c| c.container_id.clone())
        .collect();
    if !exact.is_empty() {
        let ambiguous = snapshot.containers.values().any(|c| {
            let p = norm(&c.path_meta);
            p != target && p.to_ascii_lowercase().contains(&needle)
        });
        return if ambiguous {
            Err(format!("unindexed_target:{target}"))
        } else {
            Ok(exact)
        };
    }

    // 2. `--config`-directory-relative exact match (scoped to that config's directory).
    for cfg in config_paths {
        let cfg_dir = cfg.rsplit_once('/').map_or("", |(d, _)| d);
        if cfg_dir.is_empty() {
            continue;
        }
        let candidate = format!("{cfg_dir}/{target}");
        let scoped_prefix = format!("{cfg_dir}/");
        let matched: Vec<ContainerId> = snapshot
            .containers
            .values()
            .filter(|c| norm(&c.path_meta) == candidate)
            .map(|c| c.container_id.clone())
            .collect();
        if !matched.is_empty() {
            let ambiguous = snapshot.containers.values().any(|c| {
                let p = norm(&c.path_meta);
                p.starts_with(&scoped_prefix)
                    && p != candidate
                    && p.to_ascii_lowercase().contains(&needle)
            });
            return if ambiguous {
                Err(format!("unindexed_target:{target}"))
            } else {
                Ok(matched)
            };
        }
    }

    // 3. Unique basename match across indexed containers.
    let basename_matches: Vec<&Container> = snapshot
        .containers
        .values()
        .filter(|c| {
            let p = norm(&c.path_meta);
            p.rsplit_once('/').map_or(p, |(_, f)| f) == target
        })
        .collect();
    if basename_matches.len() == 1 {
        let matched_path = norm(&basename_matches[0].path_meta);
        let ambiguous = snapshot.containers.values().any(|c| {
            let p = norm(&c.path_meta);
            p != matched_path && p.to_ascii_lowercase().contains(&needle)
        });
        return if ambiguous {
            Err(format!("unindexed_target:{target}"))
        } else {
            Ok(vec![basename_matches[0].container_id.clone()])
        };
    }

    match_vitest_dir_containers(snapshot, target, config_paths, &needle)
}

fn match_vitest_dir_containers(
    snapshot: &Snapshot,
    target: &str,
    config_paths: &[String],
    needle: &str,
) -> Result<Vec<ContainerId>, String> {
    fn norm(raw: &str) -> &str {
        raw.strip_prefix("./").unwrap_or(raw)
    }
    let dir_prefix = format!("{target}/");
    let dir_matches: Vec<ContainerId> = snapshot
        .containers
        .values()
        .filter(|c| norm(&c.path_meta).starts_with(&dir_prefix))
        .map(|c| c.container_id.clone())
        .collect();
    if !dir_matches.is_empty() {
        let ambiguous = snapshot.containers.values().any(|c| {
            let p = norm(&c.path_meta);
            !p.starts_with(&dir_prefix) && p.to_ascii_lowercase().contains(needle)
        });
        return if ambiguous {
            Err(format!("unindexed_target:{target}"))
        } else {
            Ok(dir_matches)
        };
    }
    for cfg in config_paths {
        let cfg_dir = cfg.rsplit_once('/').map_or("", |(d, _)| d);
        if cfg_dir.is_empty() {
            continue;
        }
        let scoped_prefix = format!("{cfg_dir}/");
        let candidate_prefix = format!("{cfg_dir}/{target}/");
        let scoped_matches: Vec<ContainerId> = snapshot
            .containers
            .values()
            .filter(|c| norm(&c.path_meta).starts_with(&candidate_prefix))
            .map(|c| c.container_id.clone())
            .collect();
        if !scoped_matches.is_empty() {
            let ambiguous = snapshot.containers.values().any(|c| {
                let p = norm(&c.path_meta);
                p.starts_with(&scoped_prefix)
                    && !p.starts_with(&candidate_prefix)
                    && p.to_ascii_lowercase().contains(needle)
            });
            return if ambiguous {
                Err(format!("unindexed_target:{target}"))
            } else {
                Ok(scoped_matches)
            };
        }
    }
    Err(format!("unindexed_target:{target}"))
}
