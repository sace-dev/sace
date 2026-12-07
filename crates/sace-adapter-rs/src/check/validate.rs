use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use crate::extract::parse_single_item;
use crate::model::{Diagnostic, Snapshot};
use crate::project::{Projection, locate, project_with};
use crate::resolve::{module_key_for_path, normalize_rel, path_attr};

use super::cargo_env::{
    all_targets_override, diag, find_manifest_dir, in_aux_target, manifest_for_file,
    mentions_test_cfg, pick_root, rust_containers, syntactic_checks,
};
use super::engines::{
    Ctx, adapter_diag, cargo_engine, manifest_cache_key, millis_since, ra_engine, rustc_engine,
    target_dir_for,
};
use super::epoch_nanos;
use super::manifest::{PackageScope, line_u32};
use super::mirror::membership_key;
use super::mirror::{compiler_path, deleted_container_path};
use super::snapshot_mirror::{is_cargo_manifest, sync_snapshot_mirror};
use super::state::{CheckState, Engine, Validation, sha256_bytes};
use super::{ADAPTER_SYM, monotonic_now};
use crate::model::sha256_hex;
use std::fmt::Write as _;
use std::path::Path;

#[cfg(test)]
pub(crate) fn validate_scoped(
    state: &mut CheckState,
    snap: &Snapshot,
    to_check: &BTreeSet<String>,
    engine: Engine,
) -> Validation {
    validate_scoped_with_hints(state, snap, to_check, engine, ValidateHints::default())
}

/// Optional proof from the transaction validator, which can compare with the actual base.
/// The adapter's overlay alone cannot establish that a Rust contract stayed the same.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ValidateHints {
    pub direct_packages_only: bool,
    /// An interactive check that `commit` repeats without it (`ValidationHints::advisory`):
    /// edits invisible to other crates by name may skip reverse dependents (#281).
    pub advisory: bool,
}

/// Baseline-subtraction target scope forwarded from `ValidationHints` (#317).
#[derive(Clone, Debug, Default)]
pub(crate) struct BaselineScope {
    pub paths: BTreeSet<String>,
    pub include_test_targets: bool,
}

#[cfg(test)]
pub(crate) fn validate_scoped_with_hints(
    state: &mut CheckState,
    snap: &Snapshot,
    to_check: &BTreeSet<String>,
    engine: Engine,
    hints: ValidateHints,
) -> Validation {
    validate_scoped_with_baseline(state, snap, to_check, engine, hints, None)
}

pub(crate) fn validate_scoped_with_baseline(
    state: &mut CheckState,
    snap: &Snapshot,
    to_check: &BTreeSet<String>,
    engine: Engine,
    hints: ValidateHints,
    baseline: Option<&BaselineScope>,
) -> Validation {
    let t0 = monotonic_now();
    let mut v = Validation::new(engine);
    let mut diags = validate_inner(state, snap, to_check, &mut v, hints, baseline);
    diags.sort_by(|a, b| {
        (&a.symbol_id, a.line, &a.message).cmp(&(&b.symbol_id, b.line, &b.message))
    });
    diags.dedup();
    v.diagnostics = diags;
    v.backend_ms = millis_since(t0);
    v
}

pub(super) fn validate_inner(
    state: &mut CheckState,
    snap: &Snapshot,
    to_check: &BTreeSet<String>,
    v: &mut Validation,
    hints: ValidateHints,
    baseline: Option<&BaselineScope>,
) -> Vec<Diagnostic> {
    let pre = syntactic_checks(snap, to_check);
    if !pre.is_empty() {
        return pre.into_iter().map(Diagnostic::incomplete).collect();
    }
    let checked_ctrs: BTreeSet<&str> = to_check
        .iter()
        .filter_map(|sid| snap.symbols.get(sid))
        .map(|sv| sv.container_id.as_str())
        .collect();
    let mut projections: BTreeMap<String, Projection> = BTreeMap::new();
    let mut ctr_of_path: BTreeMap<String, String> = BTreeMap::new();
    let mut out = Vec::new();
    let mut by_container = snap.live_symbols_by_container();
    for symbols in by_container.values_mut() {
        symbols.sort_by_key(|symbol| (symbol.order_rank, &symbol.symbol_id));
    }
    for c in rust_containers(snap) {
        let syms = by_container
            .get(c.container_id.as_str())
            .map(Vec::as_slice)
            .unwrap_or_default();
        match project_with(snap, &c.container_id, syms) {
            Ok(mut p) => {
                p.path = compiler_path(&p.path);
                if checked_ctrs.contains(c.container_id.as_str())
                    || baseline.is_some_and(|b| b.paths.contains(&p.path))
                {
                    let digest = sha256_bytes(p.text.as_bytes());
                    let verdict = match state.parse_memo.get(p.path.as_str()) {
                        Some((cached, v)) if *cached == digest => v.clone(),
                        _ => {
                            let v = syn::parse_file(&p.text)
                                .err()
                                .map(|e| (line_u32(e.span().start().line), e.to_string()));
                            state.parse_memo.insert(p.path.clone(), (digest, v.clone()));
                            v
                        }
                    };
                    if let Some((err_line, e)) = verdict {
                        let (sid, line) = locate(&p, &c.container_id, err_line);
                        out.push(diag(
                            &sid,
                            line,
                            format!("syntax error in projected {}: {e}", p.path),
                            None,
                        ));
                    }
                }
                ctr_of_path.insert(p.path.clone(), c.container_id.clone());
                projections.insert(p.path.clone(), p);
            }
            Err(e) => out.push(diag(&c.container_id, 1, e, None)),
        }
    }
    if !out.is_empty() {
        return out.into_iter().map(Diagnostic::incomplete).collect();
    }
    let projected_ctrs: BTreeSet<&String> = ctr_of_path.values().collect();
    for sid in to_check {
        if let Some(sv) = snap.symbols.get(sid)
            && sv.alive
            && sv.language == "rust"
            && !projected_ctrs.contains(&sv.container_id)
        {
            out.push(diag(
                sid,
                1,
                format!("container `{}` of this symbol is not in the snapshot; it cannot be type-checked (fail-closed)", sv.container_id),
                None,
            ));
        }
    }
    if !out.is_empty() {
        return out.into_iter().map(Diagnostic::incomplete).collect();
    }
    for c in snap.containers.values() {
        let path = compiler_path(&c.path_meta);
        let input = by_container.contains_key(c.container_id.as_str())
            && crate::includes::is_safe_relative(&path);
        if matches!(c.language.as_str(), "config" | "text")
            && (PackageScope::is_build_config(&path) || input)
        {
            let text = by_container
                .get(c.container_id.as_str())
                .into_iter()
                .flatten()
                .map(|sv| sv.body.as_str())
                .collect();
            projections.insert(
                path.clone(),
                Projection {
                    path,
                    text,
                    map: Vec::new(),
                },
            );
        }
    }
    if projections.is_empty() {
        return Vec::new();
    }
    let graph_manifests = projections.keys().any(|p| is_cargo_manifest(p));
    let Some(original_root) = pick_root(&state.meta.roots, snap) else {
        return vec![Diagnostic::not_run(
            ADAPTER_SYM.into(),
            1,
            "cannot locate the Cargo manifest for this snapshot: no known import root contains its files (fail-closed)".into(),
            Some("import the repo through this adapter process or set SACE_REPO_ROOT"),
        )];
    };
    let override_all = all_targets_override();
    let mut test_only: Option<BTreeSet<String>> = None;
    for (path, cid) in &ctr_of_path {
        if state.ctr_paths.peek(cid) != Some(path) {
            state.ctr_paths.insert(cid.clone(), path.clone());
        }
    }
    let deleted: BTreeSet<String> = to_check
        .iter()
        .filter_map(|sid| snap.symbols.get(sid))
        .filter(|sv| !sv.alive && !snap.containers.contains_key(&sv.container_id))
        .filter_map(|sv| deleted_container_path(state, &original_root, &sv.container_id))
        .collect();
    let snapshot_mirror = if graph_manifests {
        match sync_snapshot_mirror(state, &original_root, &projections, &deleted) {
            Ok(mirror) => Some(mirror),
            Err(e) => {
                return vec![adapter_diag(format!(
                    "snapshot mirror failed (fail-closed): {e}"
                ))];
            }
        }
    } else {
        None
    };
    let root = snapshot_mirror
        .as_ref()
        .map_or_else(|| original_root.clone(), |mirror| mirror.root.clone());
    let legacy = if graph_manifests {
        projections.contains_key("Cargo.toml").then(|| root.clone())
    } else {
        find_manifest_dir(&root)
    };
    let empty_test_only = BTreeSet::new();
    let mut groups: BTreeMap<PathBuf, (bool, BTreeSet<String>)> = baseline
        .filter(|b| !b.paths.is_empty())
        .map(|b| {
            baseline_groups(
                state,
                &root,
                legacy.as_deref(),
                b,
                &projections,
                &ctr_of_path,
                if override_all.is_some() {
                    &empty_test_only
                } else {
                    test_only.get_or_insert_with(|| test_only_containers(snap))
                },
            )
        })
        .unwrap_or_default();
    let baseline_routed = !groups.is_empty();
    let mut unscoped = false;
    let mut direct_packages_only =
        baseline_routed || (hints.direct_packages_only && !to_check.is_empty());
    let mut private_only = !baseline_routed && hints.advisory && !to_check.is_empty();
    for sid in to_check.iter().filter(|_| !baseline_routed) {
        let Some(sv) = snap.symbols.get(sid) else {
            direct_packages_only = false;
            private_only = false;
            continue;
        };
        if let Some(c) = snap.containers.get(&sv.container_id)
            && PackageScope::is_build_config(&c.path_meta)
        {
            unscoped = true;
            direct_packages_only = false;
            private_only = false;
            let path = compiler_path(&c.path_meta);
            if let Ok(manifest) =
                manifest_for_file(&mut state.meta, legacy.as_deref(), &root.join(&path))
            {
                groups.entry(manifest).or_default().0 = true;
            }
        }
        if sv.language != "rust" {
            direct_packages_only = false;
            private_only = false;
            continue;
        }
        if direct_packages_only && !is_direct_only_safe_rust_symbol(snap, sv) {
            direct_packages_only = false;
        }
        if private_only && !is_crate_private_rust_symbol(snap, sv) {
            private_only = false;
        }
        let path_meta = match snap.containers.get(&sv.container_id) {
            Some(c) if c.language == "rust" => compiler_path(&c.path_meta),
            None if !sv.alive => {
                if let Some(p) = deleted_container_path(state, &original_root, &sv.container_id) {
                    p
                } else {
                    unscoped = true;
                    continue;
                }
            }
            _ => continue,
        };
        let file = root.join(&path_meta);
        let manifest = match manifest_for_file(&mut state.meta, legacy.as_deref(), &file) {
            Ok(m) => m,
            Err(e) => {
                return vec![Diagnostic::not_run(
                    sid.clone(),
                    1,
                    format!("cannot locate the Cargo manifest of {path_meta}: {e} (fail-closed)"),
                    None,
                )];
            }
        };
        let tests = override_all.is_none()
            && (mentions_test_cfg(&sv.body)
                || in_aux_target(&file)
                || test_only
                    .get_or_insert_with(|| test_only_containers(snap))
                    .contains(&sv.container_id));
        let group = groups.entry(manifest).or_default();
        group.0 |= tests;
        group.1.insert(path_meta);
    }
    if groups.is_empty() {
        let Some(m) = legacy.clone() else {
            return vec![adapter_diag(
                "no Cargo.toml at or above the import root (fail-closed)".into(),
            )];
        };
        groups.insert(m, (false, BTreeSet::new()));
    }
    let mut diags = Vec::new();
    for (manifest_dir, (wants_tests, touched)) in groups {
        let all_targets = override_all.unwrap_or(wants_tests);
        let original_manifest = match manifest_dir.strip_prefix(&root) {
            Ok(rel) if rel.as_os_str().is_empty() => original_root.clone(),
            Ok(rel) => original_root.join(rel),
            Err(_) => manifest_dir.clone(),
        };
        let ctx = Ctx {
            root: root.clone(),
            scratch_parent: state
                .scratch_root()
                .join(manifest_cache_key(&original_manifest)),
            target_dir: target_dir_for(state, &original_manifest),
            manifest_dir,
            projections: &projections,
            ctr_of_path: &ctr_of_path,
            deleted: &deleted,
            all_targets,
            touched: (!unscoped).then_some(&touched),
            hints: ValidateHints {
                direct_packages_only: direct_packages_only || private_only,
                advisory: hints.advisory,
            },
        };
        let cache_key = baseline.and_then(|_| {
            baseline_cache_key(
                state,
                &snap.snapshot_id,
                &original_root,
                &original_manifest,
                &ctx,
                v.engine,
            )
        });
        let manifest_count = v.manifest_dirs.len();
        diags.extend(run_group_cached(state, v, &ctx, cache_key));
        if let Some(last) = v.manifest_dirs.get_mut(manifest_count) {
            *last = original_manifest.to_string_lossy().into_owned();
        }
    }
    diags
}

fn baseline_groups(
    state: &mut CheckState,
    root: &Path,
    legacy: Option<&Path>,
    baseline: &BaselineScope,
    projections: &BTreeMap<String, Projection>,
    ctr_of_path: &BTreeMap<String, String>,
    test_only: &BTreeSet<String>,
) -> BTreeMap<PathBuf, (bool, BTreeSet<String>)> {
    let mut groups: BTreeMap<PathBuf, (bool, BTreeSet<String>)> = BTreeMap::new();
    for raw_path in &baseline.paths {
        let path_meta = compiler_path(raw_path);
        let file = root.join(&path_meta);
        let Ok(manifest) = manifest_for_file(&mut state.meta, legacy, &file) else {
            continue;
        };
        let wants_tests = baseline.include_test_targets
            || in_aux_target(&file)
            || ctr_of_path
                .get(&path_meta)
                .is_some_and(|cid| test_only.contains(cid))
            || projections
                .get(&path_meta)
                .is_some_and(|p| mentions_test_cfg(&p.text))
            || fs::read_to_string(&file).is_ok_and(|text| mentions_test_cfg(&text));
        let group = groups.entry(manifest).or_default();
        group.0 |= wants_tests;
        group.1.insert(path_meta);
    }
    groups
}

fn baseline_cache_key(
    state: &CheckState,
    snap_id: &str,
    original_root: &Path,
    original_manifest: &Path,
    ctx: &Ctx<'_>,
    engine: Engine,
) -> Option<String> {
    if snap_id.is_empty() {
        return None;
    }
    let mut buf = format!(
        "{}|{}|{}|{}|{}",
        snap_id,
        manifest_cache_key(original_manifest),
        engine.name(),
        ctx.all_targets,
        membership_key(&state.meta, &ctx.manifest_dir, &ctx.manifest_dir),
    );
    if let Some(touched) = ctx.touched {
        for path in touched {
            let meta = fs::metadata(original_root.join(path)).ok();
            let len = meta.as_ref().map_or(0, fs::Metadata::len);
            let mtime = meta.and_then(|m| m.modified().ok()).map_or(0, epoch_nanos);
            let _ = write!(buf, "\nt:{path}:{len}:{mtime}");
        }
    }
    for (path, proj) in ctx.projections {
        let _ = write!(buf, "\np:{path}:{}", sha256_hex(proj.text.as_bytes()));
    }
    for path in ctx.deleted {
        let _ = write!(buf, "\nd:{path}");
    }
    Some(sha256_hex(buf.as_bytes()))
}

fn run_group_cached(
    state: &mut CheckState,
    v: &mut Validation,
    ctx: &Ctx<'_>,
    cache_key: Option<String>,
) -> Vec<Diagnostic> {
    if let Some(key) = &cache_key
        && let Some(cached) = state.baseline_cache.get(key)
    {
        v.all_targets |= ctx.all_targets;
        v.manifest_dirs
            .push(ctx.manifest_dir.to_string_lossy().into_owned());
        v.backend = "baseline-cache".into();
        return cached.clone();
    }
    let diags = validate_group(state, v, ctx);
    if let Some(key) = cache_key
        && !diags.iter().any(|d| d.symbol_id == ADAPTER_SYM)
    {
        state.baseline_cache.insert(key, diags.clone());
    }
    diags
}

/// Whether no OTHER crate can name `sv` (#281): a Rust function, inherent method, `struct`,
/// `enum` or `union` that is not `pub` (private, `pub(crate)`, `pub(super)`, `pub(in …)`), not
/// exported by attribute (`#[macro_export]`, `#[no_mangle]`, `#[export_name]`, proc macros) and
/// not a trait-impl or trait member (public through its trait). Every other kind fails closed:
/// `const` values, type aliases, `mod` declarations, `impl` blocks and macros reach other crates
/// even when not `pub`.
///
/// Advisory checks only: a crate-private type or `async fn` can still change the auto traits
/// (`Send` / `Sync`) of a public type or future, which `commit`'s full check catches.
pub(super) fn is_crate_private_rust_symbol(
    snap: &Snapshot,
    sv: &crate::model::SymbolVersion,
) -> bool {
    const EXPORTS: [&str; 4] = ["macro_export", "no_mangle", "export_name", "proc_macro"];
    if sv.language != "rust"
        || sv.visibility == "pub"
        || !matches!(sv.kind.as_str(), "function" | "struct" | "enum" | "union")
        || EXPORTS.iter().any(|export| sv.body.contains(export))
    {
        return false;
    }
    match &sv.parent_id {
        None => true,
        Some(parent_id) => snap.symbols.get(parent_id).is_some_and(|parent| {
            parent.kind == "impl"
                && matches!(
                    parse_single_item(&parent.body),
                    Ok(syn::Item::Impl(block)) if block.trait_.is_none()
                )
        }),
    }
}

/// Whether a Rust symbol's body edit is guaranteed not to alter downstream crate compilation when
/// its syntactic contract surface is unchanged.
///
/// Fails closed (returns `false`) for:
/// - dead or non-Rust symbols,
/// - non-function items (`mod`, `const`, `static`, `type`, `struct`, `enum`, `trait`, `impl`,
///   macros, etc. — e.g. `const` initializers and inline `mod { ... }` bodies affect downstream
///   crates even when `extract::surface_for` is unchanged),
/// - `trait` default methods (downstream impls inherit their bodies),
/// - `const fn` (body changes affect downstream const evaluation),
/// - `async fn` and return-position `impl Trait` (body changes alter inferred opaque auto-traits
///   like `Send`/`Sync` and lifetime captures), and
/// - `#[proc_macro*]` functions (token expansion affects downstream crates).
pub(super) fn is_direct_only_safe_rust_symbol(
    snap: &Snapshot,
    sv: &crate::model::SymbolVersion,
) -> bool {
    if !sv.alive || sv.language != "rust" {
        return false;
    }
    let has_proc_macro_attr = |attrs: &[syn::Attribute]| {
        attrs.iter().any(|attr| {
            attr.path().segments.last().is_some_and(|seg| {
                matches!(
                    seg.ident.to_string().as_str(),
                    "proc_macro" | "proc_macro_derive" | "proc_macro_attribute"
                )
            })
        })
    };
    let sig_is_safe = |sig: &syn::Signature| {
        if sig.constness.is_some() || sig.asyncness.is_some() {
            return false;
        }
        match &sig.output {
            syn::ReturnType::Default => true,
            syn::ReturnType::Type(_, ty) => !type_contains_impl_trait(ty),
        }
    };
    if let Some(parent_id) = &sv.parent_id {
        let parent_is_impl = snap
            .symbols
            .get(parent_id)
            .is_some_and(|parent| parent.kind == "impl");
        if !parent_is_impl {
            return false;
        }
        let Ok(syn::ImplItem::Fn(method)) = crate::extract::parse_impl_member(&sv.body) else {
            return false;
        };
        !has_proc_macro_attr(&method.attrs) && sig_is_safe(&method.sig)
    } else {
        let Ok(syn::Item::Fn(func)) = parse_single_item(&sv.body) else {
            return false;
        };
        !has_proc_macro_attr(&func.attrs) && sig_is_safe(&func.sig)
    }
}

/// Whether `ty` contains any return-position `impl Trait` opaque type.
pub(super) fn type_contains_impl_trait(ty: &syn::Type) -> bool {
    use syn::visit::{self, Visit};

    struct Finder {
        found: bool,
    }

    impl<'ast> Visit<'ast> for Finder {
        fn visit_type_impl_trait(&mut self, _: &'ast syn::TypeImplTrait) {
            self.found = true;
        }
    }

    let mut finder = Finder { found: false };
    visit::visit_type(&mut finder, ty);
    finder.found
}

/// Validate one manifest group: lock its scratch and target dirs (in that order, released before
/// the next group), then run the selected engine.
pub(super) fn validate_group(
    state: &mut CheckState,
    v: &mut Validation,
    ctx: &Ctx<'_>,
) -> Vec<Diagnostic> {
    let _ = fs::create_dir_all(&ctx.scratch_parent);
    let lock = match fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(ctx.scratch_parent.join(".sace.lock"))
    {
        Ok(f) => f,
        Err(e) => return vec![adapter_diag(format!("cannot open scratch lock: {e}"))],
    };
    if let Err(e) = lock.lock() {
        return vec![adapter_diag(format!("cannot lock scratch dir: {e}"))];
    }
    // Then the target dir shared by every mirror of this manifest (lock order: scratch, target).
    let _ = fs::create_dir_all(&ctx.target_dir);
    let target_lock = match fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(ctx.target_dir.join(".sace-target.lock"))
    {
        Ok(f) => f,
        Err(e) => return vec![adapter_diag(format!("cannot open target lock: {e}"))],
    };
    if let Err(e) = target_lock.lock() {
        return vec![adapter_diag(format!("cannot lock target dir: {e}"))];
    }
    v.all_targets |= ctx.all_targets;
    v.manifest_dirs
        .push(ctx.manifest_dir.to_string_lossy().into_owned());
    let diags = match v.engine {
        Engine::Cargo => cargo_engine(state, ctx, v),
        Engine::Auto | Engine::Rustc => rustc_engine(state, ctx, v),
        Engine::Ra | Engine::Hybrid => {
            let t = monotonic_now();
            let ra = ra_engine(state, ctx, v);
            v.ra_ms = Some(millis_since(t));
            match ra {
                Ok(d) if v.engine == Engine::Ra => {
                    v.backend = "ra".into();
                    v.soundness = "TypecheckOnly";
                    d
                }
                Ok(d) if !d.is_empty() => {
                    // Hybrid fast reject: trusted rustc-coded errors, no rustc spawned.
                    v.backend = "ra".into();
                    d
                }
                Ok(_) => {
                    let d = rustc_engine(state, ctx, v);
                    v.backend = format!("ra+{}", v.backend);
                    d
                }
                Err(e) => {
                    v.ra_fault = Some(e.describe());
                    v.escalated = true;
                    rustc_engine(state, ctx, v)
                }
            }
        }
    };
    drop(target_lock);
    drop(lock);
    diags
}

/// Containers compiled only under `cfg(test)` although none of their own items says so: the
/// file of an out-of-line `#[cfg(test)] mod x;` (`x.rs`, `x/mod.rs`, or its `#[path]`) and every
/// file below that module's directory. Editing one of them, or a symbol they call, must check
/// the test targets (`cargo check --all-targets`), or a test-only error is accepted.
pub(super) fn test_only_containers(snap: &Snapshot) -> BTreeSet<String> {
    let join = |a: &str, b: &str| {
        if a.is_empty() {
            b.to_string()
        } else {
            format!("{a}/{b}")
        }
    };
    let mut files: BTreeSet<String> = BTreeSet::new();
    let mut dirs: Vec<String> = Vec::new();
    for sv in snap.symbols.values() {
        if !sv.alive || sv.kind != "mod" || !sv.body.contains("test") {
            continue;
        }
        if !mentions_test_cfg(&sv.body) {
            continue;
        }
        let Some(c) = snap.containers.get(&sv.container_id) else {
            continue;
        };
        let Ok(syn::Item::Mod(m)) = parse_single_item(&sv.body) else {
            continue;
        };
        if m.content.is_some() {
            continue; // inline: its own body already mentions `cfg(test)`
        }
        let (dir, file) = c
            .path_meta
            .rsplit_once('/')
            .unwrap_or(("", c.path_meta.as_str()));
        if let Some(p) = path_attr(&m.attrs) {
            files.insert(normalize_rel(&join(dir, &p)));
            continue;
        }
        // Crate roots and `mod.rs` declare children next to themselves; `a.rs` inside `a/`.
        let base = if file == "mod.rs" || module_key_for_path(&c.path_meta).path.is_empty() {
            dir.to_string()
        } else {
            join(dir, file.trim_end_matches(".rs"))
        };
        let child = join(&base, &m.ident.to_string());
        files.insert(format!("{child}.rs"));
        dirs.push(format!("{child}/"));
    }
    rust_containers(snap)
        .filter(|c| {
            files.contains(&c.path_meta) || dirs.iter().any(|d| c.path_meta.starts_with(d.as_str()))
        })
        .map(|c| c.container_id.clone())
        .collect()
}
