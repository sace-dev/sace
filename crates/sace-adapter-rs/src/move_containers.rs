//! Rust bulk file moves. Keep declarations attached to their original owner when a file
//! leaves its normal module directory, using `#[path]` to express the new physical layout.

mod source;

use self::source::Source;
use crate::model::Snapshot;
use crate::resolve::{ModKey, manifest_lib_name, module_key_for_path};
use sace_engine::{
    ContainerMoveRequest, ContainerRename, DynamicStringWarning, ExternalFileEdit, FileRewrite,
    MovePlan, SymbolRewrite,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use syn::visit::Visit;

/// One move request (`from_path` may be a directory prefix).
type MoveRequest = ContainerMoveRequest;

/// The plan handed back to the engine.
type Plan = MovePlan;

type Rename = ContainerRename;
type Rewrite = FileRewrite;
type ExternalEdit = ExternalFileEdit;
type Warning = DynamicStringWarning;

/// A 1-based source line as the plan's `u32` line field (saturating).
fn line_u32(line: usize) -> u32 {
    u32::try_from(line).unwrap_or(u32::MAX)
}

fn normal_path(path: &str) -> Result<&str, String> {
    let path = path.trim_start_matches("./").trim_end_matches('/');
    if !crate::includes::is_safe_relative(path) || path.contains(['\\', '\0']) {
        return Err(format!("invalid repo-relative Rust move path: `{path}`"));
    }
    Ok(path)
}

fn expand(
    paths: &BTreeSet<&str>,
    moves: &[MoveRequest],
) -> Result<BTreeMap<String, String>, String> {
    if moves.is_empty() {
        return Err("plan_move_containers: moves is empty".into());
    }
    let mut renames = BTreeMap::new();
    let mut destinations = BTreeSet::new();
    for request in moves {
        let from = normal_path(&request.from_path)?;
        let to = normal_path(&request.to_path)?;
        let prefix = format!("{from}/");
        let expanded: Vec<(&str, String)> = if paths.contains(from) {
            vec![(from, to.to_string())]
        } else {
            paths
                .range(prefix.as_str()..)
                .map_while(|path| {
                    path.strip_prefix(&prefix)
                        .map(|tail| (*path, format!("{to}/{tail}")))
                })
                .collect()
        };
        if expanded.is_empty() {
            return Err(format!("no Rust container at or under `{from}`"));
        }
        for (old, new) in expanded {
            if !crate::import::is_rs_path(old) || !crate::import::is_rs_path(&new) {
                return Err(format!("Rust moves require .rs files: `{old}` -> `{new}`"));
            }
            if paths.contains(new.as_str()) || !destinations.insert(new.clone()) {
                return Err(format!(
                    "a container already exists or would be created at `{new}`"
                ));
            }
            if renames.insert(old.to_string(), new).is_some() {
                return Err(format!("Rust container `{old}` is moved twice"));
            }
        }
    }
    Ok(renames)
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn module_dir(path: &str) -> &str {
    match path.rsplit('/').next() {
        Some("lib.rs" | "main.rs" | "mod.rs") => parent(path),
        _ => path.trim_end_matches(".rs"),
    }
}

fn module_dir_for(path: &str, explicit_path: bool) -> &str {
    if explicit_path {
        parent(path)
    } else {
        module_dir(path)
    }
}

fn normalize(dir: &str, rel: &str) -> Option<String> {
    if rel.starts_with(['/', '\\']) || rel.contains(':') {
        return None;
    }
    let mut parts = Vec::new();
    let rel = rel.replace('\\', "/");
    for part in dir.split('/').chain(rel.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

fn relative(dir: &str, path: &str) -> String {
    let dir: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    let path: Vec<&str> = path.split('/').collect();
    let shared = dir.iter().zip(&path).take_while(|(a, b)| a == b).count();
    std::iter::repeat_n("..", dir.len() - shared)
        .chain(path[shared..].iter().copied())
        .collect::<Vec<_>>()
        .join("/")
}

fn default_candidates(dir: &str, name: &str) -> [String; 2] {
    [
        join(dir, &format!("{name}.rs")),
        join(dir, &format!("{name}/mod.rs")),
    ]
}

fn path_attribute(item: &syn::ItemMod) -> Option<(&syn::Attribute, &syn::LitStr)> {
    item.attrs.iter().find_map(|attr| {
        let meta = attr.meta.require_name_value().ok()?;
        if !meta.path.is_ident("path") {
            return None;
        }
        let syn::Expr::Lit(expr) = &meta.value else {
            return None;
        };
        let syn::Lit::Str(lit) = &expr.lit else {
            return None;
        };
        Some((attr, lit))
    })
}

fn declaration_target(
    file: &str,
    inline: &[String],
    name: &str,
    attr: Option<&str>,
    paths: &BTreeSet<&str>,
    explicit_path: bool,
) -> Option<String> {
    if let Some(rel) = attr {
        return normalize(&attribute_dir(file, inline, explicit_path), rel)
            .filter(|path| paths.contains(path.as_str()));
    }
    let dir = scope_dir(file, inline, explicit_path);
    default_candidates(&dir, name)
        .into_iter()
        .find(|path| paths.contains(path.as_str()))
}

fn scope_dir(file: &str, inline: &[String], explicit_path: bool) -> String {
    inline.iter().fold(
        module_dir_for(file, explicit_path).to_string(),
        |dir, name| join(&dir, name),
    )
}

fn attribute_dir(file: &str, inline: &[String], explicit_path: bool) -> String {
    if inline.is_empty() {
        parent(file).to_string()
    } else {
        scope_dir(file, inline, explicit_path)
    }
}

#[derive(Clone)]
struct Declaration {
    file: String,
    inline: Vec<String>,
    old_name: String,
    new_name: String,
    old_has_attr: bool,
}

struct ModuleDeclarations<'a> {
    file: &'a str,
    explicit_path: bool,
    paths: &'a BTreeSet<&'a str>,
    renames: &'a BTreeMap<String, String>,
    parents: &'a mut BTreeMap<String, Declaration>,
    explicit_targets: &'a mut BTreeSet<String>,
    inline: Vec<String>,
    ambiguous: &'a mut BTreeSet<String>,
}

impl<'ast> Visit<'ast> for ModuleDeclarations<'_> {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        let name = item.ident.to_string();
        if let Some((_, items)) = &item.content {
            self.inline.push(name);
            for item in items {
                self.visit_item(item);
            }
            self.inline.pop();
            return;
        }
        let attr = path_attribute(item).map(|(_, lit)| lit.value());
        if let Some(target) = declaration_target(
            self.file,
            &self.inline,
            &name,
            attr.as_deref(),
            self.paths,
            self.explicit_path,
        ) {
            let old_has_attr = attr.is_some();
            if old_has_attr {
                self.explicit_targets.insert(target.clone());
            }
            let new_name = if attr.is_none() {
                self.renames
                    .get(&target)
                    .and_then(|dest| module_key_for_path(dest).path.pop())
                    .unwrap_or_else(|| name.clone())
            } else {
                name.clone()
            };
            let declaration = Declaration {
                file: self.file.to_string(),
                inline: self.inline.clone(),
                old_name: name,
                new_name,
                old_has_attr,
            };
            if self.parents.insert(target.clone(), declaration).is_some() {
                self.ambiguous.insert(target);
            }
        }
    }
}

fn will_have_explicit_path(
    file: &str,
    parents: &BTreeMap<String, Declaration>,
    renames: &BTreeMap<String, String>,
    paths: &BTreeSet<&str>,
    memo: &mut BTreeMap<String, bool>,
    depth: usize,
) -> bool {
    if let Some(&cached) = memo.get(file) {
        return cached;
    }
    if depth > 128 {
        return false;
    }
    let Some(decl) = parents.get(file) else {
        memo.insert(file.to_string(), false);
        return false;
    };
    let explicit = if decl.old_has_attr {
        true
    } else {
        let parent_explicit =
            will_have_explicit_path(&decl.file, parents, renames, paths, memo, depth + 1);
        let parent_output = renames.get(&decl.file).map_or_else(
            || paths.get(decl.file.as_str()).copied().unwrap_or(&decl.file),
            String::as_str,
        );
        let target_output = renames
            .get(file)
            .map_or_else(|| paths.get(file).copied().unwrap_or(file), String::as_str);
        let uses_default = default_candidates(
            &scope_dir(parent_output, &decl.inline, parent_explicit),
            &decl.new_name,
        )
        .iter()
        .any(|candidate| candidate == target_output);
        !uses_default
    };
    memo.insert(file.to_string(), explicit);
    explicit
}

fn module_keys(
    file: &str,
    parents: &BTreeMap<String, Declaration>,
    renames: &BTreeMap<String, String>,
    depth: usize,
) -> Result<(ModKey, ModKey), String> {
    if depth > 128 {
        return Err(format!(
            "Rust module declarations form a cycle or exceed 128 levels at `{file}`"
        ));
    }
    if let Some(decl) = parents.get(file) {
        let (mut old, mut new) = module_keys(&decl.file, parents, renames, depth + 1)?;
        old.path.extend(decl.inline.iter().cloned());
        new.path.extend(decl.inline.iter().cloned());
        old.path.push(decl.old_name.clone());
        new.path.push(decl.new_name.clone());
        Ok((old, new))
    } else {
        let old = module_key_for_path(file);
        let new = module_key_for_path(renames.get(file).map_or(file, String::as_str));
        Ok((old, new))
    }
}

struct Workspace<'a> {
    paths: BTreeSet<&'a str>,
    renames: BTreeMap<String, String>,
    parents: BTreeMap<String, Declaration>,
    old_explicit_path: BTreeSet<String>,
    new_explicit_path: BTreeSet<String>,
    modules: BTreeMap<ModKey, ModKey>,
    crates: BTreeMap<String, Option<String>>,
}

impl Workspace<'_> {
    fn moved(&self, path: &str) -> &str {
        self.renames.get(path).map_or_else(
            || self.paths.get(path).copied().unwrap_or_default(),
            String::as_str,
        )
    }

    fn rewrite_path(
        &self,
        parts: &[String],
        old: &ModKey,
        new: &ModKey,
        allow_local: bool,
    ) -> Option<Vec<String>> {
        let first = parts.first()?;
        let supers = parts.iter().take_while(|p| *p == "super").count();
        let (prefix, consumed, external) = match first.as_str() {
            "crate" => (Vec::new(), 1, None),
            "self" => (old.path.clone(), 1, None),
            "super" => (
                old.path
                    .get(..old.path.len().checked_sub(supers)?)?
                    .to_vec(),
                supers,
                None,
            ),
            name => {
                let mut child = old.clone();
                child.path.push(name.to_string());
                if allow_local && self.modules.contains_key(&child) {
                    (old.path.clone(), 0, None)
                } else {
                    (Vec::new(), 1, Some(self.crates.get(name)?.as_ref()?))
                }
            }
        };
        let krate = external.map_or(old.krate.as_str(), String::as_str);
        let mut full = prefix;
        full.extend_from_slice(&parts[consumed..]);
        let (replacement, tail) = (0..=full.len())
            .rev()
            .find_map(|len| {
                self.modules
                    .get(&ModKey {
                        krate: krate.to_string(),
                        path: full[..len].to_vec(),
                    })
                    .map(|key| (key, &full[len..]))
            })
            .map_or_else(|| (None, full.as_slice()), |(key, tail)| (Some(key), tail));
        if replacement.is_none() && (supers == 0 && first != "self" || old == new) {
            return None;
        }
        if replacement.is_some_and(|key| key.krate != krate) {
            return None;
        }
        let mut out = vec![external.map_or("crate", |_| first).to_string()];
        if let Some(key) = replacement {
            out.extend(key.path.iter().cloned());
        }
        out.extend_from_slice(tail);
        (out != parts).then_some(out)
    }
}

fn package_dir(krate: &str) -> &str {
    if krate == "src" {
        ""
    } else {
        krate.strip_suffix("/src").unwrap_or(krate)
    }
}

fn crate_names(
    modules: &BTreeSet<String>,
    root: Option<&Path>,
) -> BTreeMap<String, Option<String>> {
    let mut names = BTreeMap::new();
    for krate in modules
        .iter()
        .filter(|k| *k == "src" || k.ends_with("/src"))
    {
        let pkg = package_dir(krate);
        let name = root
            .and_then(|root| std::fs::read_to_string(root.join(pkg).join("Cargo.toml")).ok())
            .and_then(|manifest| manifest_lib_name(&manifest))
            .or_else(|| {
                (!pkg.is_empty()).then(|| pkg.rsplit('/').next().unwrap_or(pkg).replace('-', "_"))
            });
        if let Some(name) = name {
            names
                .entry(name)
                .and_modify(|key| *key = None)
                .or_insert_with(|| Some(krate.clone()));
        }
    }
    names
}

fn manifest_edits(root: Option<&Path>, renames: &BTreeMap<String, String>) -> Vec<ExternalEdit> {
    let Some(root) = root else { return Vec::new() };
    let mut dirs = BTreeSet::new();
    for old in renames.keys() {
        let mut dir = parent(old);
        loop {
            dirs.insert(dir);
            if dir.is_empty() {
                break;
            }
            dir = parent(dir);
        }
    }
    let mut edits = Vec::new();
    for dir in dirs {
        let path = join(dir, "Cargo.toml");
        let Ok(text) = std::fs::read_to_string(root.join(&path)) else {
            continue;
        };
        let mut target_section = false;
        for (i, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                target_section = matches!(
                    trimmed.split('#').next().map(str::trim),
                    Some("[lib]" | "[[bin]]" | "[[example]]" | "[[test]]" | "[[bench]]")
                );
            }
            if target_section
                && let Some((key, value)) = trimmed.split_once('=')
                && key.trim() == "path"
                && let Some((start, end)) = literal_bounds(value)
                && let Some(old) = normalize(dir, &value[start + 1..end])
                && let Some(new) = renames.get(&old)
            {
                let offset = line.len() - line.trim_start().len() + key.len() + 1;
                edits.push(ExternalEdit {
                    path: path.clone(),
                    line: line_u32(i + 1),
                    before: line.to_string(),
                    after: format!(
                        "{}{}{}",
                        &line[..=(offset + start)],
                        relative(dir, new),
                        &value[end..]
                    ),
                    reason: "Cargo target source file moved".to_owned(),
                });
            }
        }
    }
    edits
}

fn literal_bounds(value: &str) -> Option<(usize, usize)> {
    let start = value.len() - value.trim_start().len();
    let quote = value.get(start..)?.chars().next()?;
    if !matches!(quote, '"' | '\'') {
        return None;
    }
    let end = start + 1 + value.get(start + 1..)?.find(quote)?;
    Some((start, end))
}

/// Identifiers a source text must mention for [`rewrite`] to change it or warn about it,
/// provided its own file keeps its path, module key and `#[path]` explicitness (#281).
///
/// Sound by construction: a rewritten path resolves to a moved module key whose last segment
/// the text spells (the key cannot be an ancestor of an unmoved, re-keyed-nowhere file); a
/// rewritten `mod` declaration names its moved target; `#[path]` and `include*!` targets only
/// change inside `path` attributes and `include*!` macros. Everything else is skipped without
/// a `syn` parse, which on a large workspace is most of the planner's time.
struct Prefilter {
    idents: BTreeSet<String>,
}

impl Prefilter {
    fn new(workspace: &Workspace<'_>) -> Self {
        let unraw = |name: &str| name.strip_prefix("r#").unwrap_or(name).to_string();
        let mut idents: BTreeSet<String> = ["include", "include_str", "include_bytes", "path"]
            .into_iter()
            .map(str::to_string)
            .collect();
        idents.extend(
            workspace
                .modules
                .keys()
                .filter_map(|old| old.path.last())
                .map(|name| unraw(name)),
        );
        idents.extend(
            workspace
                .renames
                .keys()
                .filter_map(|from| workspace.parents.get(from))
                .map(|decl| unraw(&decl.old_name)),
        );
        Self { idents }
    }

    /// Whether `rewrite` must parse `text` of the unmoved file `path` keyed `keys`.
    fn must_parse(
        &self,
        workspace: &Workspace<'_>,
        path: &str,
        keys: &(ModKey, ModKey),
        text: &str,
    ) -> bool {
        workspace.renames.contains_key(path)
            || keys.0 != keys.1
            || workspace.old_explicit_path.contains(path)
                != workspace.new_explicit_path.contains(path)
            || text
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|word| self.idents.contains(word))
    }
}

#[cfg(test)]
thread_local! {
    /// `syn::parse_file` calls made by [`rewrite`] on this thread (tests only).
    static REWRITE_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn rewrite(
    text: &str,
    workspace: &Workspace<'_>,
    path: &str,
    keys: &(ModKey, ModKey),
    plan: &mut Plan,
    symbol_id: Option<&str>,
) -> Result<Option<String>, String> {
    #[cfg(test)]
    REWRITE_PARSES.with(|parses| parses.set(parses.get() + 1));
    let Ok(syntax) = syn::parse_file(text) else {
        return Ok(None);
    };
    let mut source = Source {
        workspace,
        path,
        old: keys.0.clone(),
        new: keys.1.clone(),
        inline: Vec::new(),
        edits: Vec::new(),
        warnings: Vec::new(),
        name: None,
    };
    source.visit_file(&syntax);
    if let (Some(id), Some(name)) = (symbol_id, source.name) {
        plan.symbol_names.insert(id.to_string(), name);
    }
    plan.dynamic_string_warnings.extend(source.warnings);
    if source.edits.is_empty() {
        return Ok(None);
    }
    source.edits.sort_by_key(|e| (e.range.start, e.range.end));
    let mut next = String::new();
    let mut pos = 0;
    for edit in source.edits {
        next.push_str(
            text.get(pos..edit.range.start)
                .ok_or("overlapping Rust move edits")?,
        );
        next.push_str(&edit.text);
        pos = edit.range.end;
    }
    next.push_str(text.get(pos..).ok_or("Rust move edit outside source")?);
    Ok(Some(next))
}

pub(crate) fn plan(
    snapshot: &Snapshot,
    moves: &[MoveRequest],
    root: Option<&Path>,
) -> Result<Plan, String> {
    let containers: Vec<_> = snapshot
        .containers
        .values()
        .filter(|c| c.language == "rust")
        .collect();
    let paths = containers.iter().map(|c| c.path_meta.as_str()).collect();
    let renames = expand(&paths, moves)?;
    let mut by_container = snapshot.live_symbols_by_container();
    for symbols in by_container.values_mut() {
        symbols.sort_by_key(|symbol| (symbol.order_rank, &symbol.symbol_id));
    }
    let mut old_explicit_path = BTreeSet::new();
    let mut parents = BTreeMap::new();
    let mut ambiguous = BTreeSet::new();
    let mut converged = false;
    for _ in 0..=128 {
        parents = BTreeMap::new();
        ambiguous = BTreeSet::new();
        let mut next_explicit = BTreeSet::new();
        for c in &containers {
            let explicit_path = old_explicit_path.contains(&c.path_meta);
            for sv in by_container
                .get(c.container_id.as_str())
                .into_iter()
                .flatten()
            {
                if sv.kind == "mod"
                    && let Ok(syntax) = syn::parse_file(&sv.body)
                {
                    ModuleDeclarations {
                        file: &c.path_meta,
                        explicit_path,
                        paths: &paths,
                        renames: &renames,
                        parents: &mut parents,
                        explicit_targets: &mut next_explicit,
                        inline: Vec::new(),
                        ambiguous: &mut ambiguous,
                    }
                    .visit_file(&syntax);
                }
            }
            // No span outlives a container: keep proc_macro2's span map from growing.
            crate::release_spans();
        }
        if next_explicit == old_explicit_path {
            converged = true;
            break;
        }
        old_explicit_path = next_explicit;
    }
    if !converged {
        return Err("Rust #[path] module declarations form a cycle or exceed 128 levels".into());
    }
    if let Some(path) = ambiguous.iter().find(|path| renames.contains_key(*path)) {
        return Err(format!(
            "Rust module `{path}` has multiple declaring modules"
        ));
    }
    let mut explicit_memo = BTreeMap::new();
    let mut new_explicit_path = BTreeSet::new();
    for path in &paths {
        if will_have_explicit_path(path, &parents, &renames, &paths, &mut explicit_memo, 0) {
            new_explicit_path.insert((*path).to_string());
        }
    }
    let mut modules = BTreeMap::new();
    let mut keys = BTreeMap::new();
    let mut logical_destinations = BTreeMap::new();
    let mut crates = BTreeSet::new();
    for path in &paths {
        let (old, new) = module_keys(path, &parents, &renames, 0)?;
        if let Some(dest) = renames.get(*path) {
            let old_file = module_key_for_path(path);
            let new_file = module_key_for_path(dest);
            if old_file.krate != new_file.krate
                && !(old_file.path.is_empty()
                    && new_file.path.is_empty()
                    && parent(path) == parent(dest))
            {
                return Err(format!(
                    "Rust move crosses crate roots: `{path}` -> `{dest}`; relocate the file verbatim with `sgp move --raw` (`move_containers` `raw: true`), then fix its `mod` declarations and cross-crate imports in the same transaction"
                ));
            }
            if old.path.is_empty() != new.path.is_empty() {
                return Err(format!(
                    "Rust move changes a crate root into a module or vice versa: `{path}`"
                ));
            }
        }
        if old != new {
            if let Some(name) = new.path.last()
                && syn::parse_str::<syn::Ident>(name).is_err()
            {
                return Err(format!("invalid Rust module name `{name}`"));
            }
            modules.insert(old.clone(), new.clone());
        }
        if !new.path.is_empty()
            && let Some((prior_path, prior_key)) =
                logical_destinations.insert(new.clone(), (*path, old.clone()))
            && prior_key != old
        {
            return Err(format!(
                "Rust module collision after move: `{prior_path}` and `{path}`"
            ));
        }
        crates.insert(old.krate.clone());
        keys.insert(*path, (old, new));
    }
    let workspace = Workspace {
        paths,
        parents,
        old_explicit_path,
        new_explicit_path,
        renames,
        modules,
        crates: crate_names(&crates, root),
    };
    let mut plan = Plan {
        external_file_edits: manifest_edits(root, &workspace.renames),
        ..Plan::default()
    };
    let prefilter = Prefilter::new(&workspace);
    for c in containers {
        let path = c.path_meta.as_str();
        let Some(key) = keys.get(path) else { continue };
        let mut rewritten_header = Vec::with_capacity(c.external_imports.len());
        for entry in &c.external_imports {
            let rewritten = if prefilter.must_parse(&workspace, path, key, entry) {
                rewrite(entry, &workspace, path, key, &mut plan, None)?
            } else {
                None
            };
            rewritten_header.push(rewritten.unwrap_or_else(|| entry.clone()));
        }
        let external_imports = (rewritten_header != c.external_imports).then_some(rewritten_header);
        let mut symbol_rewrites = Vec::new();
        for sv in by_container
            .get(c.container_id.as_str())
            .into_iter()
            .flatten()
        {
            if !prefilter.must_parse(&workspace, path, key, &sv.body) {
                continue;
            }
            if let Some(body) = rewrite(
                &sv.body,
                &workspace,
                path,
                key,
                &mut plan,
                Some(&sv.symbol_id),
            )? {
                symbol_rewrites.push(SymbolRewrite {
                    symbol_id: sv.symbol_id.clone(),
                    body,
                });
            }
        }
        // Every span of this container's parses is gone (edits hold byte ranges only).
        crate::release_spans();
        if let Some(dest) = workspace.renames.get(path) {
            plan.container_renames.push(Rename {
                from_path: path.to_string(),
                to_path: dest.clone(),
                external_imports,
                symbol_rewrites,
            });
        } else if external_imports.is_some() || !symbol_rewrites.is_empty() {
            plan.file_rewrites.push(Rewrite {
                path: path.to_string(),
                external_imports,
                symbol_rewrites,
            });
        }
    }
    plan.container_renames
        .sort_by(|a, b| a.from_path.cmp(&b.from_path));
    plan.file_rewrites.sort_by(|a, b| a.path.cmp(&b.path));
    plan.dynamic_string_warnings
        .sort_by(|a, b| (&a.path, a.line, &a.snippet).cmp(&(&b.path, b.line, &b.snippet)));
    Ok(plan)
}

#[cfg(test)]
mod tests;
