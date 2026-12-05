use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::extract::{parse_single_item, surface_for};
use crate::model::{Diagnostic, Snapshot, sha256_hex};
use crate::resolve::{base_name, body_display_base};

use super::engines::is_aux_target_file;
use super::mirror::membership_key;
use super::snapshot_mirror::is_cargo_manifest;
use super::state::MetaCache;

pub(super) fn diag(
    symbol_id: &str,
    line: u32,
    message: String,
    suggestion: Option<String>,
) -> Diagnostic {
    Diagnostic {
        symbol_id: symbol_id.to_string(),
        line: line.max(1),
        message,
        suggestion,
    }
}

/// Phase 1: per-symbol syntax, single-item, name and contract consistency checks.
pub(super) fn syntactic_checks(snap: &Snapshot, to_check: &BTreeSet<String>) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for sid in to_check {
        let Some(sv) = snap.symbols.get(sid) else {
            continue;
        };
        if !sv.alive || sv.language != "rust" || sv.kind == "verbatim_file" {
            continue;
        }
        let details = if sv.parent_id.is_some() {
            crate::extract::parse_impl_member(&sv.body).map(|item| {
                let name = crate::extract::impl_member_info(&item).map(|(info, _)| info.name);
                (name, crate::extract::impl_member_surface(&sv.body, &item))
            })
        } else {
            parse_single_item(&sv.body)
                .map(|item| (body_display_base(&item), surface_for(&sv.body)))
        };
        let (name, surface) = match details {
            Ok(details) => details,
            Err((line, msg)) => {
                out.push(diag(sid, line, msg, None));
                continue;
            }
        };
        if let Some(name) = name
            && name != base_name(&sv.display_name)
        {
            out.push(diag(
                sid,
                1,
                format!(
                    "body defines `{name}` but the symbol's display_name is `{}`",
                    sv.display_name
                ),
                Some(
                    "rename via the symbol's display_name instead of editing the item name".into(),
                ),
            ));
        }
        // A contract recorded before boundary lines existed (same native face) is not stale.
        if surface != sv.contract.surface
            && crate::bridges::strip_lines(&surface) != sv.contract.surface
        {
            out.push(diag(
                sid,
                1,
                format!("stale contract: the body's public face is `{surface}` but the recorded contract is `{}`", sv.contract.surface),
                Some(format!("set contract_surface to: {surface}")),
            ));
        }
    }
    out
}

pub(super) fn rust_containers(snap: &Snapshot) -> impl Iterator<Item = &crate::model::Container> {
    snap.containers.values().filter(|c| c.language == "rust")
}

/// Pick the import root whose files best match the snapshot's containers.
pub(crate) fn pick_root(roots: &[PathBuf], snap: &Snapshot) -> Option<PathBuf> {
    let mut cands: Vec<PathBuf> = roots.to_vec();
    if let Ok(env_root) = std::env::var("SACE_REPO_ROOT") {
        let p = sace_host::canonical_plain(Path::new(&env_root))
            .unwrap_or_else(|_| PathBuf::from(env_root));
        cands.retain(|r| r != &p);
        cands.push(p);
    }
    let mut best: Option<(usize, PathBuf)> = None;
    for r in cands.iter().rev() {
        let score = rust_containers(snap)
            .filter(|c| r.join(&c.path_meta).is_file())
            .count();
        if score > 0 && best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, r.clone()));
        }
    }
    if best.is_some() {
        return best.map(|(_, r)| r);
    }
    if snap
        .containers
        .values()
        .any(|c| is_cargo_manifest(&c.path_meta))
    {
        return cands.into_iter().last();
    }
    // Fallback for transactions touching ONLY newly created SACE-only files that do not yet exist
    // on disk: pick the candidate root whose existing ancestor directories contain a Cargo.toml
    // for those paths.
    for r in cands.iter().rev() {
        let score = rust_containers(snap)
            .filter(|c| has_manifest_ancestor(r, &r.join(&c.path_meta)))
            .count();
        if score > 0 && best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, r.clone()));
        }
    }
    best.map(|(_, r)| r)
}

pub(super) fn has_manifest_ancestor(root: &Path, file: &Path) -> bool {
    let mut cur = file.parent();
    while let Some(dir) = cur {
        if dir.join("Cargo.toml").is_file() {
            return true;
        }
        if dir == root {
            break;
        }
        cur = dir.parent();
    }
    false
}

/// Canonical Cargo workspace root of the package in `pkg_dir`, exactly as Cargo resolves it
/// (`members` globs, `exclude`, a standalone `[workspace]`, `package.workspace`).
pub(super) fn workspace_root_of(state: &mut MetaCache, pkg_dir: &Path) -> Result<PathBuf, String> {
    if let Some((ws, key)) = state.ws_of.peek(pkg_dir)
        && *key == membership_key(state, pkg_dir, ws)
    {
        let hit = ws.clone();
        let _ = state.ws_of.get(pkg_dir);
        return Ok(hit);
    }
    let meta = metadata(state, pkg_dir)?;
    let canon = |p: &str| {
        let path = Path::new(p);
        sace_host::canonical_plain(path).unwrap_or_else(|_| path.components().collect())
    };
    let ws = canon(meta["workspace_root"].as_str().unwrap_or(""));
    for pkg in meta["packages"].as_array().into_iter().flatten() {
        if let Some(dir) = pkg["manifest_path"]
            .as_str()
            .map(canon)
            .and_then(|m| m.parent().map(Path::to_path_buf))
        {
            let key = membership_key(state, &dir, &ws);
            state.ws_of.insert(dir, (ws.clone(), key));
        }
    }
    let key = membership_key(state, pkg_dir, &ws);
    state.ws_of.insert(pkg_dir.to_path_buf(), (ws.clone(), key));
    Ok(ws)
}

/// The manifest dir that validates `file` (an absolute path under the import `root`):
/// - the legacy manifest (nearest `Cargo.toml` at or above the import root) when the file lives
///   below it in the SAME Cargo workspace — so a member-crate import keeps its fast package-only
///   mirror (with `[workspace.lints]` and `[patch]` carried into the synthesized manifest);
/// - otherwise the file's own Cargo workspace root (a nested standalone `[workspace]` or an
///   `exclude`d sub-workspace), resolved by Cargo itself;
/// - otherwise (a package whose workspace root does not contain it) the package dir.
///
/// A package Cargo cannot place falls back to its own dir to report Cargo's error.
pub(super) fn manifest_for_file(
    state: &mut MetaCache,
    legacy: Option<&Path>,
    file: &Path,
) -> Result<PathBuf, String> {
    let pkg_dir = file
        .parent()
        .and_then(find_manifest_dir)
        .ok_or_else(|| format!("no Cargo.toml above {}", file.display()))?;
    let Ok(ws) = workspace_root_of(state, &pkg_dir) else {
        return Ok(pkg_dir);
    };
    if let Some(l) = legacy
        && file.starts_with(l)
        && workspace_root_of(state, l).ok().as_ref() == Some(&ws)
    {
        return Ok(l.to_path_buf());
    }
    if file.starts_with(&ws) {
        Ok(ws)
    } else {
        Ok(pkg_dir)
    }
}

/// Does this body only compile under `cfg(test)` (or contain test functions)? Then cargo must
/// check the test targets too, or a test-only error is accepted.
pub(super) fn mentions_test_cfg(body: &str) -> bool {
    if ["#[test]", "::test]", "::test("]
        .iter()
        .any(|p| body.contains(p))
    {
        return true;
    }
    let mut rest = body;
    while let Some(i) = rest.find("cfg") {
        rest = &rest[i + 3..];
        let tail = rest.strip_prefix("_attr").unwrap_or(rest).trim_start();
        let Some(inner) = tail.strip_prefix('(') else {
            continue;
        };
        let mut depth = 1usize;
        let mut end = inner.len();
        for (j, c) in inner.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = j;
                        break;
                    }
                }
                _ => {}
            }
        }
        if inner[..end]
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|w| w == "test")
        {
            return true;
        }
    }
    false
}

/// `SACE_RS_ALL_TARGETS`: `1`/`true`/`on` always checks every target, `0`/`false`/`off` never
/// does, unset (or anything else) decides per call ([`needs_all_targets`]).
pub(super) fn all_targets_override() -> Option<bool> {
    match std::env::var("SACE_RS_ALL_TARGETS")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Test, bench and example files are only compiled by cargo with `--all-targets`.
pub(super) fn in_aux_target(file: &Path) -> bool {
    let Some(pkg) = file.parent().and_then(find_manifest_dir) else {
        return false;
    };
    file.strip_prefix(&pkg)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .is_ok_and(|r| is_aux_target_file(&r))
}

pub(super) fn find_manifest_dir(root: &Path) -> Option<PathBuf> {
    let mut cur = Some(root);
    while let Some(d) = cur {
        if d.join("Cargo.toml").is_file() {
            // Rebuild from components so a slash-separated snapshot path uses native separators.
            return Some(d.components().collect());
        }
        cur = d.parent();
    }
    None
}

pub(crate) fn cargo_bin() -> String {
    std::env::var("SACE_CARGO")
        .or_else(|_| std::env::var("CARGO"))
        .unwrap_or_else(|_| "cargo".into())
}

/// A parent `cargo test`'s per-package environment must never leak into nested cargo / RA runs.
pub(crate) const CARGO_ENV_SCRUB: &[&str] = &[
    "CARGO_MANIFEST_DIR",
    "CARGO_PKG_NAME",
    "CARGO_PRIMARY_PACKAGE",
    "CARGO_CRATE_NAME",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
];

pub(super) fn cargo_cmd() -> Command {
    let mut cmd = background_command(cargo_bin());
    for k in CARGO_ENV_SCRUB {
        cmd.env_remove(k);
    }
    if let Some(jobs) = default_build_jobs(
        std::env::var("CARGO_BUILD_JOBS").ok().as_deref(),
        std::env::var("SACE_CARGO_JOBS").ok().as_deref(),
        available_cores(),
    ) {
        cmd.env("CARGO_BUILD_JOBS", jobs);
    }
    cmd.stdin(Stdio::null());
    cmd
}

/// Logical cores this process may use (1 when unknown).
pub(crate) fn available_cores() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
}

/// `CARGO_BUILD_JOBS` to set on a background cargo run, or `None` to leave the environment alone.
/// An explicit, non-empty `CARGO_BUILD_JOBS` is never overridden. Otherwise a positive
/// `SACE_CARGO_JOBS` wins, else a third of the cores clamped to 2..=6: several concurrent
/// validations (each a cargo with its own rustc pool) must not oversubscribe a laptop.
pub(crate) fn default_build_jobs(
    explicit: Option<&str>,
    sace_jobs: Option<&str>,
    cores: usize,
) -> Option<String> {
    if explicit.is_some_and(|v| !v.trim().is_empty()) {
        return None;
    }
    let n = sace_jobs
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| (cores / 3).clamp(2, 6));
    Some(n.to_string())
}

/// The `nice` binary used to lower the CPU priority of background builds.
pub(crate) const NICE_BIN: &str = "/usr/bin/nice";

/// Niceness for background cargo / rustc runs from `SACE_BUILD_NICE`: unset, empty or unparsable
/// means 10, `0` (or negative) disables it, larger values are capped at 19. Only `nice` is used,
/// never a `QoS` / background policy, so Apple Silicon keeps the work on performance cores.
pub(crate) fn build_niceness(raw: Option<&str>) -> Option<u8> {
    let n = raw
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(10);
    u8::try_from(n.clamp(0, 19)).ok().filter(|n| *n > 0)
}

/// `program` run through `nice -n <niceness>` when a niceness is given and `nice_bin` exists,
/// else `program` itself. `nice` execs `program` in place (same pid, same process group, same
/// stdio), so exit codes, output and process-group kills are unchanged.
pub(crate) fn niced_command(
    program: impl AsRef<std::ffi::OsStr>,
    niceness: Option<u8>,
    nice_bin: &Path,
) -> Command {
    match niceness {
        Some(n) if cfg!(unix) && nice_bin.is_file() => {
            let mut cmd = sace_host::command(nice_bin);
            cmd.arg("-n").arg(n.to_string()).arg(program);
            cmd
        }
        _ => sace_host::command(program),
    }
}

/// A background build tool (`cargo`, replayed `rustc`) at the `SACE_BUILD_NICE` priority.
pub(crate) fn background_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    niced_command(
        program,
        build_niceness(std::env::var("SACE_BUILD_NICE").ok().as_deref()),
        Path::new(NICE_BIN),
    )
}

/// `cargo metadata --no-deps` of `manifest_dir`, cached until any manifest that decides its
/// workspace changes ([`membership_key`]). Shared via `Arc` so repeated callers do not deep-clone
/// the JSON tree (issue #301).
pub(crate) fn metadata(
    state: &mut MetaCache,
    manifest_dir: &Path,
) -> Result<std::sync::Arc<Value>, String> {
    if let Some((key, v)) = state.metadata.peek(manifest_dir)
        && *key == metadata_key(state, manifest_dir, v)
    {
        let hit = std::sync::Arc::clone(v);
        let _ = state.metadata.get(manifest_dir);
        return Ok(hit);
    }
    let out = cargo_cmd()
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(manifest_dir.join("Cargo.toml"))
        .current_dir(manifest_dir)
        .output()
        .map_err(|e| format!("failed to run `{} metadata`: {e}", cargo_bin()))?;
    if !out.status.success() {
        return Err(format!(
            "`cargo metadata` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let v: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("bad cargo metadata JSON: {e}"))?;
    let v = std::sync::Arc::new(v);
    let key = metadata_key(state, manifest_dir, &v);
    state
        .metadata
        .insert(manifest_dir.to_path_buf(), (key, std::sync::Arc::clone(&v)));
    Ok(v)
}

/// Cache key of a `cargo metadata` result: [`membership_key`] plus the content of every package
/// manifest it lists, so an edited dependency list (a new workspace edge) refreshes the package
/// graph that `-p` scoping walks.
pub(super) fn metadata_key(state: &MetaCache, manifest_dir: &Path, meta: &Value) -> String {
    let ws_root = PathBuf::from(meta["workspace_root"].as_str().unwrap_or(""));
    let mut s = membership_key(state, manifest_dir, &ws_root);
    for pkg in meta["packages"].as_array().into_iter().flatten() {
        if let Some(m) = pkg["manifest_path"].as_str() {
            let h = fs::read(m).map_or_else(|_| "-".into(), |b| sha256_hex(&b));
            _ = write!(s, "\n{m}={h}");
        }
    }
    sha256_hex(s.as_bytes())
}
