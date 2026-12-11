//! Intra-crate name resolution over a snapshot: module tree (from file paths and `mod` items),
//! `use` imports (incl. re-exports and globs), and `refs` / `dep_order` extraction.
//!
//! Resolution is deliberately syntactic and over-approximating: an extra edge only widens
//! `impacted`, and real soundness comes from `cargo check` over the whole crate in
//! `validate_scoped`.

mod crate_index;
mod visitor;
mod workspace;

pub(crate) use self::crate_index::CrateIndex;
use crate::extract::type_name;
#[cfg(test)]
use crate::model::SymbolVersion;
use crate::model::{EdgeKind, Snapshot};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use syn::{Item, UseTree};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ModKey {
    pub krate: String,
    pub path: Vec<String>,
}

impl ModKey {
    fn root(&self) -> ModKey {
        ModKey {
            krate: self.krate.clone(),
            path: Vec::new(),
        }
    }
    fn parent(&self) -> Option<ModKey> {
        if self.path.is_empty() {
            return None;
        }
        let mut p = self.path.clone();
        p.pop();
        Some(ModKey {
            krate: self.krate.clone(),
            path: p,
        })
    }
    fn child(&self, name: &str) -> ModKey {
        let mut p = self.path.clone();
        p.push(name.to_string());
        ModKey {
            krate: self.krate.clone(),
            path: p,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ItemRef {
    pub sym: String,
    pub kind: String,
    pub namespace: String,
}

#[derive(Debug, Clone)]
enum Res {
    Mod(ModKey),
    Item(ItemRef),
}

#[derive(Debug, Default)]
struct ModInfo {
    ctr: Option<String>,
    items: BTreeMap<String, Vec<ItemRef>>,
    child_mods: BTreeMap<String, ModKey>,
    /// Child module containers in declaration order (for `dep_order`).
    child_order: Vec<String>,
    uses: BTreeMap<String, Vec<String>>,
    use_order: Vec<Vec<String>>,
    globs: Vec<Vec<String>>,
    /// `globs` resolved to their target modules ONCE in `CrateIndex::build` (declaration order,
    /// deduplicated, never the module itself).
    glob_mods: Vec<ModKey>,
}

/// Namespace preference order of one lookup; the first entry identifies it in the memo.
type Pref = &'static [&'static str];

const TYPE_FIRST: Pref = &["type", "value", "macro"];
const VALUE_FIRST: Pref = &["value", "type", "macro"];
const MACRO_FIRST: Pref = &["macro", "value", "type"];

/// Bound on the glob-target fixed point in `CrateIndex::build`. A glob path normally resolves
/// without other globs (`super::*`, `crate::a::*`), so this converges in 1–2 rounds.
const GLOB_FIXPOINT_ROUNDS: usize = 8;

/// Cycle guard of one top-level resolution: the explicit `use` re-exports currently being
/// followed. Re-entering one is a cycle (`a::X` -> `b::X` -> `a::X`), which is cut (as `None`),
/// and every lookup whose answer depended on a cut is kept out of the memo.
#[derive(Default)]
struct Guard {
    active: BTreeSet<(ModKey, String)>,
    cut: bool,
}

/// One module's own answer to a name lookup, before its glob imports are consulted.
enum Local {
    Found(Res),
    /// An explicit `use` for the name exists but does not resolve: globs are not consulted.
    Stop,
    Continue,
}

fn is_type_kind(kind: &str) -> bool {
    matches!(
        kind,
        "struct" | "enum" | "union" | "trait" | "trait_alias" | "type_alias"
    )
}

pub(crate) fn base_name(display: &str) -> &str {
    display
        .rsplit_once('#')
        .filter(|(_, suffix)| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
        .map_or(display, |(name, _)| name)
}

/// Module key of a `.rs` file from its repo-relative path. `tests/`, `examples/` and `benches/`
/// targets are recognised at any depth (`crates/x/tests/api.rs`), not only at the repo root.
pub(crate) fn module_key_for_path(path_meta: &str) -> ModKey {
    let comps: Vec<&str> = path_meta.split('/').collect();
    let (krate, rest): (String, Vec<&str>) =
        if let Some(i) = comps.iter().rposition(|c| *c == "src") {
            let rest = comps[i + 1..].to_vec();
            if rest.first() == Some(&"bin") && rest.len() >= 2 {
                if rest.len() == 2 {
                    return ModKey {
                        krate: path_meta.to_string(),
                        path: Vec::new(),
                    };
                }
                (comps[..i + 3].join("/"), comps[i + 3..].to_vec())
            } else {
                (comps[..=i].join("/"), rest)
            }
        } else if let Some(i) = comps
            .iter()
            .rposition(|c| matches!(*c, "tests" | "examples" | "benches"))
            .filter(|i| i + 1 < comps.len())
        {
            // `<pkg>/tests/api.rs` is its own crate; `<pkg>/tests/it/main.rs` roots crate
            // `<pkg>/tests/it`, whose `mod`s live next to it.
            if i + 2 == comps.len() {
                return ModKey {
                    krate: path_meta.to_string(),
                    path: Vec::new(),
                };
            }
            (comps[..i + 2].join("/"), comps[i + 2..].to_vec())
        } else {
            (String::new(), comps)
        };
    let mut path: Vec<String> = rest.iter().map(ToString::to_string).collect();
    if let Some(last) = path.pop() {
        let is_root = path.is_empty() && (last == "lib.rs" || last == "main.rs");
        if !is_root && last != "mod.rs" {
            path.push(last.trim_end_matches(".rs").to_string());
        }
    }
    ModKey { krate, path }
}

/// Flatten a `use` tree into `(alias, path)` pairs and glob prefixes.
pub(crate) fn flatten_use(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    out: &mut Vec<(String, Vec<String>)>,
    globs: &mut Vec<Vec<String>>,
) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            flatten_use(&p.tree, prefix, out, globs);
            prefix.pop();
        }
        UseTree::Name(n) => {
            let name = n.ident.to_string();
            if name == "self" {
                if let Some(last) = prefix.last() {
                    out.push((last.clone(), prefix.clone()));
                }
            } else {
                let mut p = prefix.clone();
                p.push(name.clone());
                out.push((name, p));
            }
        }
        UseTree::Rename(r) => {
            let name = r.ident.to_string();
            let mut p = prefix.clone();
            if name != "self" {
                p.push(name);
            }
            out.push((r.rename.to_string(), p));
        }
        UseTree::Glob(_) => globs.push(prefix.clone()),
        UseTree::Group(g) => {
            for t in &g.items {
                flatten_use(t, prefix, out, globs);
            }
        }
    }
}

type MemoKey = (ModKey, String, &'static str);

/// A leading `::` starts in the extern prelude, bypassing local names.
fn absolute_prefix(absolute: bool) -> Vec<String> {
    if absolute {
        vec![String::new()]
    } else {
        Vec::new()
    }
}

/// Whether the `mod` item `body` lexes as an inline module (`mod name { .. }`): its `mod name`
/// is followed by a brace group. Lexing is far cheaper than parsing a whole test module; a body
/// that does not lex answers `false` (the caller then parses it as before).
fn is_inline_mod(body: &str) -> bool {
    let Ok(tokens) = body.parse::<TokenStream>() else {
        return false;
    };
    let mut after_mod = 0usize;
    for token in tokens {
        match (&token, after_mod) {
            (TokenTree::Ident(ident), 0) if ident == "mod" => after_mod = 1,
            (TokenTree::Ident(_), 1) => after_mod = 2,
            (TokenTree::Group(group), 2) => return group.delimiter() == Delimiter::Brace,
            (_, 0) => {}
            _ => return false,
        }
    }
    false
}

pub(crate) fn path_attr(attrs: &[syn::Attribute]) -> Option<String> {
    attrs.iter().find_map(|a| {
        if !a.path().is_ident("path") {
            return None;
        }
        if let syn::Meta::NameValue(nv) = &a.meta
            && let syn::Expr::Lit(l) = &nv.value
            && let syn::Lit::Str(s) = &l.lit
        {
            return Some(s.value());
        }
        None
    })
}

pub(crate) fn normalize_rel(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out.join("/")
}

/// Live symbols that may be invalidated when `target`'s face changes: every symbol with a
/// resolved edge to it, plus structural children.
pub(crate) fn impacted(snap: &Snapshot, target: &str) -> BTreeSet<String> {
    snap.symbols
        .values()
        .filter(|sv| sv.alive && sv.symbol_id != target)
        .filter(|sv| {
            sv.refs
                .iter()
                .any(|e| e.to == target && e.kind != EdgeKind::Unresolved)
                || sv.parent_id.as_deref() == Some(target)
        })
        .map(|sv| sv.symbol_id.clone())
        .collect()
}

/// `display_name` of impl / item `body` re-derived, for the name consistency check.
pub(crate) fn body_display_base(item: &Item) -> Option<String> {
    Some(match item {
        Item::Fn(f) => f.sig.ident.to_string(),
        Item::Struct(s) => s.ident.to_string(),
        Item::Enum(e) => e.ident.to_string(),
        Item::Union(u) => u.ident.to_string(),
        Item::Trait(t) => t.ident.to_string(),
        Item::TraitAlias(t) => t.ident.to_string(),
        Item::Type(t) => t.ident.to_string(),
        Item::Const(c) => c.ident.to_string(),
        Item::Static(s) => s.ident.to_string(),
        Item::Mod(m) => m.ident.to_string(),
        Item::Impl(i) => crate::extract::impl_name(i),
        Item::Macro(m) => m.ident.as_ref()?.to_string(),
        _ => return None,
    })
}

#[expect(dead_code, reason = "helper used by impl-block resolution tests")]
pub(crate) fn self_type_name(i: &syn::ItemImpl) -> String {
    type_name(&i.self_ty)
}

/// Package dir (`""` for the repo root) of a test / example / bench / binary crate key, whose
/// code reaches the package's library by its crate name; `None` for a library crate.
fn aux_package(krate: &str) -> Option<String> {
    let comps: Vec<&str> = krate.split('/').collect();
    let i = comps
        .iter()
        .rposition(|c| matches!(*c, "tests" | "examples" | "benches" | "src"))?;
    if comps[i] == "src" && !matches!(comps.get(i + 1), Some(&"bin" | &"main.rs")) {
        return None;
    }
    Some(comps[..i].join("/"))
}

/// Library crate name of package `pkg` (relative to `root`): `[lib] name`, else `[package]
/// name`, from its `Cargo.toml` when `root` is known (`Cargo.toml` is never in the snapshot),
/// else the package directory name; `-` becomes `_`.
fn lib_crate_name(pkg: &str, root: Option<&Path>) -> Option<String> {
    if let Some(root) = root
        && let Ok(toml) = std::fs::read_to_string(root.join(pkg).join("Cargo.toml"))
        && let Some(name) = manifest_lib_name(&toml)
    {
        return Some(name);
    }
    let dir = if pkg.is_empty() {
        root?.file_name()?.to_string_lossy().into_owned()
    } else {
        pkg.rsplit('/').next()?.to_string()
    };
    Some(dir.replace('-', "_"))
}

/// `[lib] name`, else `[package] name`, of a `Cargo.toml` (a line scan; no TOML dependency).
pub(crate) fn manifest_lib_name(toml: &str) -> Option<String> {
    let mut section = String::new();
    let (mut package, mut lib) = (None, None);
    for line in toml.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            section = l.trim_matches(['[', ']', ' ']).to_string();
            continue;
        }
        let Some((key, value)) = l.split_once('=') else {
            continue;
        };
        if key.trim() != "name" {
            continue;
        }
        let value = value.split('#').next().unwrap_or("").trim();
        let value = value.trim_matches(['"', '\'']).to_string();
        match section.as_str() {
            "package" => package = Some(value),
            "lib" => lib = Some(value),
            _ => {}
        }
    }
    lib.or(package)
        .filter(|n| !n.is_empty())
        .map(|n| n.replace('-', "_"))
}

/// Parent directory (`""` for root) of a Cargo manifest path (`Cargo.toml` or `.../Cargo.toml`).
pub(crate) fn cargo_manifest_dir(path: &str) -> Option<String> {
    let normalized = path.replace('\\', "/");
    if normalized == "Cargo.toml" {
        Some(String::new())
    } else {
        normalized.strip_suffix("/Cargo.toml").map(str::to_owned)
    }
}

/// Deepest directory in `manifest_dirs` that encloses `path` (where `""` matches everything).
pub(crate) fn enclosing_manifest_dir<'a>(
    path: &str,
    manifest_dirs: &'a BTreeSet<String>,
) -> Option<&'a str> {
    let mut dir = path.rsplit_once('/').map_or("", |(d, _)| d);
    loop {
        if let Some(found) = manifest_dirs.get(dir) {
            return Some(found.as_str());
        }
        if dir.is_empty() {
            return None;
        }
        dir = dir.rsplit_once('/').map_or("", |(d, _)| d);
    }
}

/// Package directory inferred from a Rust source path when no `Cargo.toml` manifest is present.
fn inferred_package_dir(path_meta: &str) -> String {
    let key = module_key_for_path(path_meta);
    if let Some(pkg) = aux_package(&key.krate) {
        return pkg;
    }
    if key.krate == "src" {
        return String::new();
    }
    if let Some(pkg) = key.krate.strip_suffix("/src") {
        return pkg.to_owned();
    }
    if path_meta == "build.rs" {
        return String::new();
    }
    if let Some(pkg) = path_meta.strip_suffix("/build.rs") {
        return pkg.to_owned();
    }
    path_meta
        .rsplit_once('/')
        .map_or_else(String::new, |(d, _)| d.to_owned())
}

/// Cargo manifest directories visible to `snap`: taken strictly from `Cargo.toml` containers in
/// `snap` when any exist, falling back to checking `root` on disk only when `snap` has none
/// (Rust-only unit tests without a config adapter).
pub(crate) fn collect_manifest_dirs(snap: &Snapshot, root: Option<&Path>) -> BTreeSet<String> {
    let mut dirs: BTreeSet<String> = snap
        .containers
        .values()
        .filter_map(|c| cargo_manifest_dir(&c.path_meta))
        .collect();
    if dirs.is_empty()
        && let Some(root) = root
    {
        for c in snap.containers.values().filter(|c| c.language == "rust") {
            let mut rel = c.path_meta.rsplit_once('/').map_or("", |(d, _)| d);
            loop {
                let candidate = if rel.is_empty() {
                    root.join("Cargo.toml")
                } else {
                    root.join(rel).join("Cargo.toml")
                };
                if candidate.is_file() {
                    dirs.insert(rel.to_owned());
                    break;
                }
                if rel.is_empty() {
                    break;
                }
                rel = rel.rsplit_once('/').map_or("", |(d, _)| d);
            }
        }
    }
    dirs
}

/// Cargo package directory of a Rust container `path_meta` given `manifest_dirs`.
pub(crate) fn rust_package_dir(path_meta: &str, manifest_dirs: &BTreeSet<String>) -> String {
    let normalized = path_meta.replace('\\', "/");
    if let Some(dir) = enclosing_manifest_dir(&normalized, manifest_dirs) {
        return dir.to_owned();
    }
    inferred_package_dir(&normalized)
}

/// Link all un-parented crate roots in the same Cargo package (`[lib]`, `[[bin]]`, `[[test]]`,
/// `[[bench]]`, `[[example]]`, `build.rs`, and custom target paths) in a star topology so every
/// closure slice touching a package carries all of its declared targets from the snapshot (#137).
fn build_pkg_siblings(
    snap: &Snapshot,
    root: Option<&Path>,
    mods: &BTreeMap<ModKey, ModInfo>,
) -> BTreeMap<String, Vec<String>> {
    let declared_children: BTreeSet<&str> = mods
        .values()
        .flat_map(|info| info.child_order.iter().map(String::as_str))
        .collect();
    let manifest_dirs = collect_manifest_dirs(snap, root);
    let mut by_pkg: BTreeMap<String, Vec<(bool, String, String)>> = BTreeMap::new();
    for c in snap.containers.values().filter(|c| c.language == "rust") {
        if declared_children.contains(c.container_id.as_str()) {
            continue;
        }
        let pkg = rust_package_dir(&c.path_meta, &manifest_dirs);
        let normalized = c.path_meta.replace('\\', "/");
        let is_not_lib = if pkg.is_empty() {
            normalized != "src/lib.rs"
        } else {
            normalized != format!("{pkg}/src/lib.rs")
        };
        by_pkg
            .entry(pkg)
            .or_default()
            .push((is_not_lib, normalized, c.container_id.clone()));
    }
    let mut siblings = BTreeMap::new();
    for mut roots in by_pkg.into_values() {
        if roots.len() < 2 {
            continue;
        }
        roots.sort();
        let hub = roots[0].2.clone();
        let others: Vec<String> = roots.into_iter().skip(1).map(|(_, _, cid)| cid).collect();
        for other in &others {
            siblings.insert(other.clone(), vec![hub.clone()]);
        }
        siblings.insert(hub, others);
    }
    siblings
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod workspace_dependency_tests;

#[cfg(test)]
mod pkg_siblings_tests;

#[cfg(test)]
mod use_import_call_tests;
