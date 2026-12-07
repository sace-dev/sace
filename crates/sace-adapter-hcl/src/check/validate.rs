use std::collections::{BTreeMap, BTreeSet};

use sace_model::{Diagnostic, EdgeKind, Snapshot, SymbolId, SymbolVersion};

use super::analyze::{Ref, definitions, references};
use super::hook::{ValidateHook, run_hook};
use super::parse::{Parsed, parse};
use super::{
    UNRESOLVED_PREFIX, is_hcl_path, is_module_path, is_override_path, line_of, module_dir,
};

/// Where an address is declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefSite {
    pub symbol_id: SymbolId,
    pub display_name: String,
    pub path: String,
    pub at: usize,
    pub line: u32,
    pub nested: bool,
    pub overrides: bool,
}

/// Every live member of one module: `(container path, members in order)`.
pub(super) type ModuleFiles<'a> = Vec<(&'a str, Vec<&'a SymbolVersion>)>;

/// Live members of container `cid` in projection order.
pub fn members<'a>(snap: &'a Snapshot, cid: &str) -> Vec<&'a SymbolVersion> {
    let mut seen = BTreeSet::new();
    let mut out = snap.live_symbols_in_container(cid);
    out.retain(|symbol| seen.insert(symbol.symbol_id.as_str()));
    out.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    out
}

/// The `.tf` / `.tofu` files of module `dir` (a `name.tf` shadowed by `name.tofu` is skipped, as
/// `OpenTofu` does).
fn module_files<'a>(snap: &'a Snapshot, dir: &str) -> ModuleFiles<'a> {
    let ctrs: Vec<(&str, &str)> = snap
        .containers
        .values()
        .filter(|c| is_module_path(&c.path_meta) && module_dir(&c.path_meta) == dir)
        .map(|c| (c.path_meta.as_str(), c.container_id.as_str()))
        .collect();
    let paths: BTreeSet<String> = ctrs.iter().map(|(p, _)| p.to_ascii_lowercase()).collect();
    let mut out: ModuleFiles<'a> = ctrs
        .into_iter()
        .filter(|(p, _)| {
            let lower = p.to_ascii_lowercase();
            lower
                .strip_suffix(".tf")
                .is_none_or(|stem| !paths.contains(&format!("{stem}.tofu")))
        })
        .map(|(p, cid)| (p, members(snap, cid)))
        .collect();
    out.sort_by(|a, b| a.0.cmp(b.0));
    out
}

/// Accepted unresolved references (`var.x`, `aws_instance.y`, ...) recorded on `sv`.
pub fn baseline(sv: &SymbolVersion) -> BTreeSet<String> {
    sv.refs
        .iter()
        .filter(|e| e.kind == EdgeKind::Unresolved)
        .map(|e| {
            e.to.strip_prefix(UNRESOLVED_PREFIX)
                .unwrap_or(&e.to)
                .to_string()
        })
        .collect()
}

fn index_module(
    files: &ModuleFiles<'_>,
    parsed: &BTreeMap<&str, Parsed>,
) -> BTreeMap<String, Vec<DefSite>> {
    let mut index: BTreeMap<String, Vec<DefSite>> = BTreeMap::new();
    for (path, mems) in files {
        for sv in mems {
            let Some(p) = parsed
                .get(sv.symbol_id.as_str())
                .filter(|p| p.errors.is_empty())
            else {
                continue;
            };
            for d in definitions(&sv.body, p) {
                index.entry(d.address).or_default().push(DefSite {
                    symbol_id: sv.symbol_id.clone(),
                    display_name: sv.display_name.clone(),
                    path: (*path).to_string(),
                    at: d.at,
                    line: line_of(&sv.body, d.at),
                    nested: d.nested,
                    overrides: is_override_path(path),
                });
            }
        }
    }
    index
}

/// References of `sv` (a live member of a module `.tf` file) that no block of its module declares,
/// ignoring the baseline: what an importer records as `Unresolved` edges ([`Ref::baseline_key`]).
pub fn unresolved_in_module(snap: &Snapshot, sv: &SymbolVersion) -> Vec<Ref> {
    let Some(path) = snap
        .containers
        .get(&sv.container_id)
        .map(|c| c.path_meta.as_str())
        .filter(|p| is_module_path(p))
    else {
        return Vec::new();
    };
    let files = module_files(snap, module_dir(path));
    let parsed: BTreeMap<&str, Parsed> = files
        .iter()
        .flat_map(|(_, m)| m.iter())
        .map(|m| (m.symbol_id.as_str(), parse(&m.body)))
        .collect();
    let index = index_module(&files, &parsed);
    let own = parse(&sv.body);
    if !own.errors.is_empty() {
        return Vec::new();
    }
    let mut seen = BTreeSet::new();
    references(&sv.body, &own)
        .into_iter()
        .map(|r| r.reference)
        .filter(|r| !index.contains_key(&r.address()) && seen.insert(r.clone()))
        .collect()
}

pub(super) fn diag(sid: &SymbolId, line: u32, message: String, suggestion: &str) -> Diagnostic {
    Diagnostic {
        symbol_id: sid.clone(),
        line: line.max(1),
        message,
        suggestion: Some(suggestion.to_string()),
    }
}

pub(super) fn module_name(dir: &str) -> &str {
    if dir.is_empty() { "." } else { dir }
}

/// Validate the HCL symbols of `to_check` (hook configured from the environment).
pub fn validate(snap: &Snapshot, to_check: &BTreeSet<SymbolId>) -> Vec<Diagnostic> {
    validate_with(snap, to_check, &ValidateHook::from_env())
}

/// Validate the HCL symbols of `to_check` with an explicit `hook` configuration.
pub fn validate_with(
    snap: &Snapshot,
    to_check: &BTreeSet<SymbolId>,
    hook: &ValidateHook,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let mut dirs: BTreeSet<&str> = BTreeSet::new();
    let mut broken: BTreeSet<&str> = BTreeSet::new();
    let mut file_keys: BTreeMap<&str, FileKeys<'_>> = BTreeMap::new();
    for sid in to_check {
        let Some(sv) = snap.symbols.get(sid) else {
            continue;
        };
        let Some(path) = snap
            .containers
            .get(&sv.container_id)
            .map(|c| c.path_meta.as_str())
            .filter(|p| is_hcl_path(p))
        else {
            continue;
        };
        let module = is_module_path(path);
        if module {
            dirs.insert(module_dir(path));
        }
        if !sv.alive {
            continue;
        }
        if let Some(e) = parse(&sv.body).errors.first() {
            // The rest of the module goes unchecked.
            out.push(
                diag(
                    sid,
                    line_of(&sv.body, e.at),
                    format!("HCL syntax error: {}", e.message),
                    e.suggestion,
                )
                .incomplete(),
            );
            if module {
                broken.insert(module_dir(path));
            }
        } else if !module {
            let keys = file_keys
                .entry(sv.container_id.as_str())
                .or_insert_with(|| top_level_keys(snap, &sv.container_id));
            out.extend(redefined_key_diags(sv, path, keys));
        }
    }
    for dir in dirs.difference(&broken) {
        out.extend(check_module(snap, dir, to_check, hook));
    }
    out
}

/// Top-level attribute names of one file: `name -> [(symbol, byte offset)]`.
type FileKeys<'a> = BTreeMap<String, Vec<(&'a SymbolId, usize)>>;

/// Top-level attribute names of every member of container `cid`.
fn top_level_keys<'a>(snap: &'a Snapshot, cid: &str) -> FileKeys<'a> {
    let mut keys: FileKeys<'a> = BTreeMap::new();
    for sv in members(snap, cid) {
        let p = parse(&sv.body);
        for a in p.attrs.iter().filter(|a| a.depth == 0) {
            keys.entry(a.name.clone())
                .or_default()
                .push((&sv.symbol_id, a.at));
        }
    }
    keys
}

/// Top-level attributes of `sv` (a `.tfvars` / `.hcl` member) that another member of the same
/// file assigns too (Terraform rejects a redefined attribute).
fn redefined_key_diags(sv: &SymbolVersion, path: &str, keys: &FileKeys<'_>) -> Vec<Diagnostic> {
    let p = parse(&sv.body);
    p.attrs
        .iter()
        .filter(|a| a.depth == 0)
        .filter(|a| {
            keys.get(&a.name)
                .is_some_and(|sites| sites.iter().any(|(sid, _)| **sid != sv.symbol_id))
        })
        .map(|a| {
            diag(
                &sv.symbol_id,
                line_of(&sv.body, a.at),
                format!(
                    "attribute `{}` is assigned more than once in `{path}`",
                    a.name
                ),
                "keep a single assignment of each top-level attribute per file",
            )
        })
        .collect()
}

/// Duplicate-address, unresolved-reference and (opt-in) external-validator checks of module `dir`.
fn check_module(
    snap: &Snapshot,
    dir: &str,
    to_check: &BTreeSet<SymbolId>,
    hook: &ValidateHook,
) -> Vec<Diagnostic> {
    let files = module_files(snap, dir);
    let parsed: BTreeMap<&str, Parsed> = files
        .iter()
        .flat_map(|(_, m)| m.iter())
        .map(|m| (m.symbol_id.as_str(), parse(&m.body)))
        .collect();
    let index = index_module(&files, &parsed);
    // Addresses declared by symbols this transaction deleted from the module.
    let module_paths: BTreeSet<&str> = files.iter().map(|(p, _)| *p).collect();
    let vacated: BTreeSet<String> = to_check
        .iter()
        .filter_map(|sid| snap.symbols.get(sid))
        .filter(|sv| !sv.alive)
        .filter(|sv| {
            snap.containers
                .get(&sv.container_id)
                .is_some_and(|c| module_paths.contains(c.path_meta.as_str()))
        })
        .flat_map(|sv| {
            let p = parse(&sv.body);
            definitions(&sv.body, &p)
                .into_iter()
                .map(|d| d.address)
                .collect::<Vec<_>>()
        })
        .filter(|a| !index.contains_key(a))
        .collect();
    let mut out = Vec::new();
    for (path, mems) in &files {
        for sv in mems {
            let Some(p) = parsed
                .get(sv.symbol_id.as_str())
                .filter(|p| p.errors.is_empty())
            else {
                continue;
            };
            let checked = to_check.contains(&sv.symbol_id);
            if checked && !is_override_path(path) {
                out.extend(duplicate_diags(sv, p, &index));
            }
            let dependent = sv
                .refs
                .iter()
                .any(|e| e.kind != EdgeKind::Unresolved && to_check.contains(&e.to));
            if checked || dependent || !vacated.is_empty() {
                out.extend(unresolved_diags(
                    sv,
                    p,
                    &index,
                    &vacated,
                    checked || dependent,
                    dir,
                ));
            }
        }
    }
    if !hook.is_enabled() {
        return out;
    }
    if !out.is_empty() {
        // The external validator is skipped once the built-in checks fail.
        return out.into_iter().map(Diagnostic::incomplete).collect();
    }
    let fallback = files
        .iter()
        .flat_map(|(_, m)| m.iter())
        .find(|sv| to_check.contains(&sv.symbol_id))
        .or_else(|| files.iter().flat_map(|(_, m)| m.iter()).next());
    fallback.map_or(out, |fallback| {
        run_hook(hook, &files, &fallback.symbol_id, dir)
    })
}

fn duplicate_diags(
    sv: &SymbolVersion,
    p: &Parsed,
    index: &BTreeMap<String, Vec<DefSite>>,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for d in definitions(&sv.body, p).into_iter().filter(|d| !d.nested) {
        let other = index.get(&d.address).and_then(|sites| {
            sites.iter().find(|s| {
                !(s.nested || s.overrides || (s.symbol_id == sv.symbol_id && s.at == d.at))
            })
        });
        if let Some(o) = other {
            let place = if o.symbol_id == sv.symbol_id {
                format!("at line {} of this same symbol", o.line)
            } else {
                format!("by `{}` in `{}` (line {})", o.display_name, o.path, o.line)
            };
            out.push(diag(
                &sv.symbol_id,
                line_of(&sv.body, d.at),
                format!("duplicate block address `{}`: also declared {place}", d.address),
                "rename one of the blocks (and its references) or delete the duplicate; every address must be unique within its module",
            ));
        }
    }
    out
}

fn unresolved_diags(
    sv: &SymbolVersion,
    p: &Parsed,
    index: &BTreeMap<String, Vec<DefSite>>,
    vacated: &BTreeSet<String>,
    full: bool,
    dir: &str,
) -> Vec<Diagnostic> {
    let base = baseline(sv);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for site in references(&sv.body, p) {
        let r = &site.reference;
        let address = r.address();
        let removed = vacated.contains(&address);
        if index.contains_key(&address)
            || base.contains(&r.display())
            || !(full || removed)
            || !seen.insert(r.clone())
        {
            continue;
        }
        let why = if removed {
            " (its declaration was deleted in this transaction)"
        } else {
            ""
        };
        out.push(diag(
            &sv.symbol_id,
            line_of(&sv.body, site.at),
            format!(
                "unresolved reference `{}`: no {} is declared in module `{}`{why}",
                r.display(),
                r.declaration(),
                module_name(dir)
            ),
            "declare it in a `.tf` file of the same module (in the same transaction), or fix the reference",
        ));
    }
    out
}
