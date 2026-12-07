use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::import;
use crate::model::{Diagnostic, sha256_hex};
use crate::project::{Projection, locate};
use crate::ra_daemon::{self, RaConfig, RaDaemon, RaError};
use crate::rustc_direct;

use super::cargo_env::{cargo_bin, cargo_cmd, diag};
use super::manifest::PackageScope;
use super::mirror::{
    Mirror, PathMap, compiler_path, compiler_path_is_absolute, compiler_relative_to, sync_mirror,
};
use super::state::{CheckState, RaSlot, Validation};
use super::validate::ValidateHints;
use super::{
    ADAPTER_SYM, CRATE_SYM, advance_mtime_past, mirror_watermark_path, monotonic_now,
    read_watermark, wall_now, write_watermark,
};

pub(super) fn span_location(span: &Value) -> (String, u32) {
    (
        span["file_name"].as_str().unwrap_or("").to_string(),
        span["line_start"]
            .as_u64()
            .map_or(1, |line| u32::try_from(line).unwrap_or(u32::MAX)),
    )
}

/// Walk macro expansions outward until the span lands in a file of this crate.
pub(super) fn in_crate_span<'a>(span: &'a Value, scratch: &Path) -> &'a Value {
    let mut cur = span;
    for _ in 0..16 {
        let f = compiler_path(cur["file_name"].as_str().unwrap_or(""));
        let local = !f.starts_with('<')
            && (!compiler_path_is_absolute(&f) || compiler_relative_to(&f, scratch).is_some());
        if local {
            return cur;
        }
        match cur.get("expansion").and_then(|e| e.get("span")) {
            Some(s) if s.is_object() => cur = s,
            _ => return span,
        }
    }
    cur
}

/// The diagnostic of one `rustc` error. It is always [`Diagnostic::incomplete`]: cargo never
/// checks the dependents of a failed crate, and an unresolved name stops `rustc` before type
/// checking the rest of its own crate.
pub(super) fn rustc_to_diag(
    msg: &Value,
    mirror: &Mirror,
    projections: &BTreeMap<String, Projection>,
    ctr_of_path: &BTreeMap<String, String>,
) -> Option<Diagnostic> {
    let level = msg["level"].as_str().unwrap_or("");
    if !level.starts_with("error") {
        return None;
    }
    let text = msg["message"].as_str().unwrap_or("").to_string();
    let spans = msg["spans"].as_array().cloned().unwrap_or_default();
    if spans.is_empty() && text.starts_with("aborting due to") {
        return None;
    }
    let code = msg["code"]["code"].as_str();
    let head = match code {
        Some(c) => format!("error[{c}]: {text}"),
        None => format!("error: {text}"),
    };
    let suggestion = msg["children"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|c| {
            if c["level"].as_str() != Some("help") {
                return None;
            }
            let m = c["message"].as_str().unwrap_or("").to_string();
            let repl = c["spans"]
                .as_array()
                .and_then(|s| s.first())
                .and_then(|s| s["suggested_replacement"].as_str());
            Some(match repl {
                Some(r) => format!("{m}: `{r}`"),
                None => m,
            })
        });
    let Some(primary) = spans
        .iter()
        .find(|s| s["is_primary"].as_bool() == Some(true))
        .or(spans.first())
    else {
        return Some(diag(CRATE_SYM, 1, head, suggestion).incomplete());
    };
    let span = in_crate_span(primary, mirror.local_root());
    let (file, line) = span_location(span);
    let label = span["label"].as_str().filter(|l| !l.is_empty());
    let rel = mirror.snapshot_path(&file);
    let message = match label {
        Some(l) => format!("{head} — {l} (rustc, {rel}:{line})"),
        None => format!("{head} (rustc, {rel}:{line})"),
    };
    match (projections.get(&rel), ctr_of_path.get(&rel)) {
        (Some(p), Some(cid)) => {
            let byte = span["byte_start"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok());
            let (sid, l) = byte.filter(|&n| n < p.text.len()).map_or_else(
                || locate(p, cid, line),
                |n| crate::project::locate_byte(p, cid, line, n),
            );
            Some(diag(&sid, l, message, suggestion).incomplete())
        }
        _ => Some(diag(CRATE_SYM, line, message, suggestion).incomplete()),
    }
}

pub(super) fn adapter_diag(message: String) -> Diagnostic {
    Diagnostic::not_run(ADAPTER_SYM.into(), 1, message, None)
}

pub(super) fn millis_since(t: Instant) -> u128 {
    t.elapsed().as_millis()
}

/// Everything the backends share for one `validate_scoped` call.
pub(super) struct Ctx<'a> {
    pub(super) root: PathBuf,
    pub(super) manifest_dir: PathBuf,
    pub(super) scratch_parent: PathBuf,
    /// `CARGO_TARGET_DIR` for this original manifest (see `target_dir_for`).
    pub(super) target_dir: PathBuf,
    pub(super) projections: &'a BTreeMap<String, Projection>,
    pub(super) ctr_of_path: &'a BTreeMap<String, String>,
    /// Snapshot paths of containers deleted by this change (removed from the mirror).
    pub(super) deleted: &'a BTreeSet<String>,
    pub(super) all_targets: bool,
    /// Snapshot paths of every file this group's `to_check` symbols live in (deleted ones
    /// included), or `None` when some changed file is unknown or is build configuration: only
    /// then may a workspace check be narrowed to the affected packages ([`PackageScope::for_check`]).
    pub(super) touched: Option<&'a BTreeSet<String>>,
    pub(super) hints: ValidateHints,
}

pub(super) fn join_prefix(prefix: &str, p: &str) -> String {
    if prefix.is_empty() {
        p.to_string()
    } else {
        format!("{prefix}/{p}")
    }
}

/// Outcome of one `cargo check` run on the mirror.
pub(super) struct CargoRun {
    pub(super) diags: Vec<Diagnostic>,
    pub(super) success: bool,
    pub(super) stdout: String,
    /// When cargo finished (`None`: it never ran): the mirror's new mtime watermark (#296).
    pub(super) finished: Option<SystemTime>,
}

/// One target dir per ORIGINAL manifest. Cargo's unit hash for a path package is relative to its
/// workspace root, so two mirrors of the same package (or two checkouts of one project) would
/// otherwise share `lib<name>-<hash>.rmeta` and mtime freshness could replay one mirror's verdict
/// for the other — a false accept. Mirrors of the same manifest share the dir under
/// `.sace-target.lock` and the last-builder marker (`prepare_shared_target`).
pub(super) fn target_dir_for(state: &CheckState, manifest_dir: &Path) -> PathBuf {
    state.target_root().join(manifest_cache_key(manifest_dir))
}

pub(super) fn manifest_cache_key(path: &Path) -> String {
    sha256_hex(cache_path_key(path).as_bytes())[..16].to_owned()
}

/// The one spelling of `path` for cache keys and the last-mirror marker (#284): canonicalized
/// when it exists (drive aliases, junctions, symlinks), THEN normalized, so a Windows verbatim
/// `\\?\C:\x` and an ordinary `C:/x` / `c:\x` spelling of one directory share a key.
pub(super) fn cache_path_key(path: &Path) -> String {
    sace_host::canonical_plain(path)
        .map_or_else(|_| cache_path(path), |canonical| cache_path(&canonical))
}

pub(super) fn cache_path(path: &Path) -> String {
    normalize_cache_path(&path.to_string_lossy(), cfg!(windows))
}

pub(super) fn normalize_cache_path(path: &str, windows: bool) -> String {
    if windows {
        let mut path = compiler_path(path);
        if matches!(path.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic()) {
            path[..1].make_ascii_uppercase();
        }
        path
    } else {
        path.to_owned()
    }
}

pub(super) const LAST_MIRROR_MARKER: &str = ".sace-last-mirror";

/// Build-completion watermark of a shared target dir (#296), beside [`LAST_MIRROR_MARKER`]:
/// when the last `cargo check` into it finished, whichever mirror ran it.
pub(super) const LAST_BUILD_MARKER: &str = ".sace-last-build";

/// Cargo's target lock is held by the caller. A mirror switch can change every package's
/// sources. A recapture in the same mirror only needs to dirty the selected primary packages,
/// so unchanged projected dependencies stay fresh.
pub(super) fn prepare_shared_target(mirror: &Mirror, ctx: &Ctx<'_>, force: bool) {
    let current = cache_path_key(&mirror.scratch);
    let same_mirror =
        fs::read_to_string(ctx.target_dir.join(LAST_MIRROR_MARKER)).is_ok_and(|last| {
            let last = Path::new(last.trim_end());
            cache_path(last) == current || (last.is_absolute() && cache_path_key(last) == current)
        });
    if force || !same_mirror {
        let selected = if same_mirror {
            mirror.scope.as_ref()
        } else {
            None
        };
        // Past this mirror's own last build AND the target dir's, whichever mirror ran it
        // (#296): the target's units may come from another mirror's later build.
        let watermark = [
            read_watermark(&mirror_watermark_path(mirror.root())),
            read_watermark(&ctx.target_dir.join(LAST_BUILD_MARKER)),
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(UNIX_EPOCH);
        touch_overlay(mirror, ctx.projections, selected, watermark);
    }
}

pub(super) fn run_cargo(mirror: &Mirror, ctx: &Ctx<'_>, capture: Option<&Path>) -> CargoRun {
    let target_dir = ctx.target_dir.clone();
    // An incremental snapshot check can legitimately have fresh units. Leave their
    // mtimes alone and let the capture path fall back to warm Cargo when needed.
    let snapshot_backed = mirror.layout.as_ref() == Some(&ctx.root);
    prepare_shared_target(mirror, ctx, capture.is_some() && !snapshot_backed);
    let mut cmd = cargo_cmd();
    cmd.args(["check", "--message-format=json", "--quiet", "--keep-going"]);
    if mirror.workspace_mode {
        match &mirror.scope {
            Some(scope) => {
                for pkg in &scope.selected {
                    cmd.arg("-p").arg(pkg);
                }
            }
            None => {
                cmd.arg("--workspace");
            }
        }
    }
    if ctx.all_targets {
        cmd.arg("--all-targets");
    }
    if std::env::var("SACE_RS_OFFLINE").is_ok_and(|v| v == "1") {
        cmd.arg("--offline");
    }
    cmd.current_dir(&mirror.scratch)
        .env("CARGO_TARGET_DIR", &target_dir);
    if let Some(dir) = capture {
        // Only an executable that runs `crate::rustc_wrapper_entry` first answers the
        // `RUSTC_WRAPPER` protocol (a test harness or a host without the hook would not).
        let wrapper = if crate::wrapper_capable() {
            std::env::current_exe()
        } else {
            Err(std::io::Error::other(
                "this executable does not install the RUSTC_WRAPPER hook",
            ))
        };
        match wrapper {
            Ok(me) => {
                cmd.env("RUSTC_WRAPPER", me)
                    .env(rustc_direct::CAPTURE_ENV, dir)
                    .env_remove("RUSTC_WORKSPACE_WRAPPER");
            }
            Err(e) => {
                eprintln!("sace-adapter-rs: no current_exe for capture ({e}); plain cargo check");
            }
        }
    }
    let output = cmd.output();
    let output = match output {
        Ok(o) => o,
        Err(e) => {
            return CargoRun {
                diags: vec![adapter_diag(format!(
                    "failed to run `{} check`: {e} (fail-closed)",
                    cargo_bin()
                ))],
                success: false,
                stdout: String::new(),
                finished: None,
            };
        }
    };
    let finished = wall_now();
    let _ = fs::write(
        target_dir.join(LAST_MIRROR_MARKER),
        cache_path_key(&mirror.scratch),
    );
    // Whichever mirror builds into this target dir next must land past this build (#296).
    write_watermark(&target_dir.join(LAST_BUILD_MARKER), finished);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let mut diags = Vec::new();
    let mut build_ok = None;
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match v["reason"].as_str() {
            Some("compiler-message") => {
                if let Some(d) =
                    rustc_to_diag(&v["message"], mirror, ctx.projections, ctx.ctr_of_path)
                {
                    diags.push(d);
                }
            }
            Some("build-finished") => build_ok = v["success"].as_bool(),
            _ => {}
        }
    }
    let success = output.status.success() && build_ok == Some(true);
    if diags.is_empty() && !success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr
            .lines()
            .rev()
            .take(20)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        diags.push(adapter_diag(format!(
            "`cargo check` failed without rustc diagnostics (fail-closed): {}",
            tail.join("\n")
        )));
    }
    CargoRun {
        diags,
        success,
        stdout,
        finished: Some(finished),
    }
}

pub(super) fn cargo_engine(
    state: &mut CheckState,
    ctx: &Ctx<'_>,
    v: &mut Validation,
) -> Vec<Diagnostic> {
    let mut mirror = match sync_mirror(
        state,
        &ctx.root,
        &ctx.manifest_dir,
        ctx.projections,
        ctx.deleted,
        "crate",
    ) {
        Ok(m) => m,
        Err(e) => {
            return vec![adapter_diag(format!(
                "cargo scratch mirror failed (fail-closed): {e}"
            ))];
        }
    };
    mirror.scope = PackageScope::for_check(state, ctx, &mirror);
    v.packages = mirror.scope.as_ref().map(|s| s.selected.clone());
    let t = monotonic_now();
    let run = run_cargo(&mirror, ctx, None);
    if let Some(finished) = run.finished {
        state.note_mirror_build(mirror.root(), finished);
    }
    v.rustc_ms = Some(millis_since(t));
    v.backend = "cargo".into();
    run.diags
}

/// Force cargo to re-run rustc for every unit that contains an overlay file (a capture needs the
/// invocation even when cargo would consider the unit fresh); each lands past `watermark`.
pub(super) fn touch_overlay(
    mirror: &Mirror,
    projections: &BTreeMap<String, Projection>,
    selected: Option<&PackageScope>,
    watermark: SystemTime,
) {
    let t = wall_now();
    for path in projections.keys() {
        let p = if let Some(relative) = mirror.paths.to_mirror(path) {
            if selected.is_some_and(|scope| !scope.selects(&relative)) {
                continue;
            }
            mirror.scratch.join(relative)
        } else if let Some(layout) = &mirror.layout
            && selected.is_none()
            && mirror.is_external(path)
        {
            layout.join(path)
        } else {
            continue;
        };
        if let Ok(f) = fs::File::options().write(true).open(&p) {
            let previous = f.metadata().and_then(|meta| meta.modified()).ok();
            let _ = f.set_modified(t);
            drop(f);
            // A touch must still move it forward when `t` does not (#284).
            advance_mtime_past(&p, previous, watermark);
        }
    }
}

/// Direct `rustc` (`auto` / `rustc`): replay captured flags while the dependency fingerprint is
/// unchanged; otherwise (cold, drift, any replay error) re-capture through a real `cargo check`,
/// whose own diagnostics are the verdict for this call.
pub(super) fn rustc_engine(
    state: &mut CheckState,
    ctx: &Ctx<'_>,
    v: &mut Validation,
) -> Vec<Diagnostic> {
    let mut mirror = match sync_mirror(
        state,
        &ctx.root,
        &ctx.manifest_dir,
        ctx.projections,
        ctx.deleted,
        "crate",
    ) {
        Ok(m) => m,
        Err(e) => {
            return vec![adapter_diag(format!(
                "cargo scratch mirror failed (fail-closed): {e}"
            ))];
        }
    };
    mirror.scope = PackageScope::for_check(state, ctx, &mirror);
    v.packages = mirror.scope.as_ref().map(|s| s.selected.clone());
    // Captured units depend on the package selection: one cache entry per selection.
    let key = format!(
        "{}|all_targets={}|packages={}",
        mirror.scratch.display(),
        ctx.all_targets,
        mirror
            .scope
            .as_ref()
            .map_or_else(|| "*".to_string(), |s| s.selected.join(","))
    );
    let t = monotonic_now();
    let why = match state.flags.get(&key) {
        None => "no captured flags".to_string(),
        Some(entry) => {
            let fp = scoped_fingerprint(&mirror, ctx, &entry.units, &entry.dep_artifacts);
            if fp == entry.fingerprint {
                match rustc_direct::run_direct(&entry.units, &ctx.scratch_parent.join("direct-out"))
                {
                    Ok(msgs) => {
                        v.rustc_ms = Some(millis_since(t));
                        v.backend = "rustc-direct".into();
                        return msgs
                            .iter()
                            .filter_map(|m| {
                                rustc_to_diag(m, &mirror, ctx.projections, ctx.ctr_of_path)
                            })
                            .collect();
                    }
                    Err(e) => {
                        state.flags.remove(&key);
                        format!("direct rustc replay rejected: {e}")
                    }
                }
            } else {
                state.flags.remove(&key);
                "dependency fingerprint changed".to_string()
            }
        }
    };
    let cap_dir = ctx.scratch_parent.join("capture");
    let _ = fs::remove_dir_all(&cap_dir);
    if let Err(e) = fs::create_dir_all(&cap_dir) {
        return vec![adapter_diag(format!(
            "cannot create capture dir: {e} (fail-closed)"
        ))];
    }
    let run = run_cargo(&mirror, ctx, Some(&cap_dir));
    if let Some(finished) = run.finished {
        state.note_mirror_build(mirror.root(), finished);
    }
    v.rustc_ms = Some(millis_since(t));
    v.backend = "cargo-capture".into();
    // Primary = the selected packages' manifests; an unselected member is a prebuilt dependency.
    let primary = |manifest: &Path| {
        let path = compiler_path(&manifest.to_string_lossy());
        compiler_relative_to(&path, &mirror.scratch)
            .is_some_and(|rel| mirror.scope.as_ref().is_none_or(|scope| scope.selects(rel)))
    };
    let cached = if !run.success {
        "not cached: build failed".to_string()
    } else if rustc_direct::capture_incomplete_by(&run.stdout, primary) {
        "not cached: a primary unit stayed fresh".to_string()
    } else {
        match rustc_direct::read_captures(&cap_dir) {
            Ok(units) if !units.is_empty() => {
                let arts = rustc_direct::dependency_artifacts_by(&run.stdout, primary);
                match rustc_direct::replay_safe(&units, &arts) {
                    Ok(()) => {
                        let fp = scoped_fingerprint(&mirror, ctx, &units, &arts);
                        let n = units.len();
                        state.flags.insert(key, units, arts, fp);
                        format!("cached {n} unit(s)")
                    }
                    Err(e) => format!("not cached (replay unsafe): {e}"),
                }
            }
            Ok(_) => "not cached: no invocation captured".to_string(),
            Err(e) => format!("not cached: {e}"),
        }
    };
    v.note = Some(format!("{why}; {cached}"));
    run.diags
}

/// The replay cache key: [`rustc_direct::fingerprint`] plus the snapshot text of every file
/// replay does not recompile from source but is built from: members outside the `-p` selection,
/// and the external path packages of a nested workspace ([`Mirror::layout`]), whose edits must
/// force a re-capture instead of a replay against a stale dependency artifact.
pub(super) fn scoped_fingerprint(
    mirror: &Mirror,
    ctx: &Ctx<'_>,
    units: &[rustc_direct::Invocation],
    dep_artifacts: &BTreeSet<String>,
) -> String {
    let base = rustc_direct::fingerprint(&mirror.scratch, units, dep_artifacts);
    let prebuilt = |path: &str| {
        if mirror.is_external(path) {
            return Some(format!("external:{path}"));
        }
        let relative = mirror.paths.to_mirror(path)?;
        mirror
            .scope
            .as_ref()
            .is_some_and(|scope| !scope.selects(&relative))
            .then_some(relative)
    };
    let mut s = base;
    let package_dirs: BTreeSet<&String> = units
        .iter()
        .filter_map(|unit| unit.env.get("CARGO_MANIFEST_DIR"))
        .collect();
    for dir in package_dirs {
        let manifest = Path::new(dir).join("Cargo.toml");
        let hash = fs::read(&manifest).map_or_else(|_| "missing".into(), |b| sha256_hex(&b));
        _ = write!(s, "\n{}|{hash}", manifest.display());
    }
    let local_root = mirror
        .layout
        .clone()
        .unwrap_or_else(|| mirror.scratch.join(&mirror.paths.root_prefix));
    for directory in &mirror.external {
        let manifest = local_root.join(directory).join("Cargo.toml");
        if let Ok(bytes) = fs::read(manifest) {
            _ = write!(s, "\nmanifest:{directory}|{}", sha256_hex(&bytes));
        }
    }
    for (path, p) in ctx.projections {
        let build_config = PackageScope::is_build_config(path)
            && (mirror.paths.to_mirror(path).is_some() || mirror.is_external(path));
        if let Some(rel) = build_config
            .then(|| path.clone())
            .or_else(|| prebuilt(path))
        {
            _ = write!(s, "\n{rel}|{}", sha256_hex(p.text.as_bytes()));
        }
    }
    for path in ctx.deleted {
        if let Some(rel) = prebuilt(path) {
            _ = write!(s, "\n{rel}|deleted");
        }
    }
    sha256_hex(s.as_bytes())
}

/// RA error codes that may reject an edit without rustc: real rustc error codes and syntax
/// errors. Anything RA-specific is "uncertain" and escalates to rustc instead.
pub(super) fn ra_code_trusted(code: &str) -> bool {
    code == "syntax-error"
        || (code.len() == 5
            && code.starts_with('E')
            && code[1..].bytes().all(|b| b.is_ascii_digit()))
}

/// Files of non-lib/bin targets are only type-checked by cargo with `--all-targets`.
pub(super) fn is_aux_target_file(rel_to_manifest: &str) -> bool {
    ["tests/", "benches/", "examples/"]
        .iter()
        .any(|d| rel_to_manifest.starts_with(d))
}

/// The first compile-time input of `projections` (a non-Rust file that is not build
/// configuration: an `include_str!` / `include_bytes!` / `include!` target the router
/// materialized, #188) whose bytes differ from rust-analyzer's view of it, the base mirror at
/// `root` (or that lies outside that mirror). rust-analyzer only overlays Rust documents and
/// reads every other file from that view, so its verdict is trusted when this is `None`: inputs
/// identical to the checkout no longer disable it, while a SACE-only or edited one still
/// escalates to rustc.
pub(super) fn stale_compile_time_input(
    projections: &BTreeMap<String, Projection>,
    paths: &PathMap,
    root: &Path,
) -> Option<String> {
    projections
        .iter()
        .filter(|(path, _)| !import::is_rs_path(path) && !PackageScope::is_build_config(path))
        .find(|(path, projection)| {
            paths.to_mirror(path).is_none_or(|rel| {
                fs::read(root.join(rel)).ok().as_deref() != Some(projection.text.as_bytes())
            })
        })
        .map(|(path, _)| path.clone())
}

/// Warm rust-analyzer. `Ok` only for a trusted verdict; every other outcome is an `RaError` the
/// caller escalates on.
pub(super) fn ra_engine(
    state: &mut CheckState,
    ctx: &Ctx<'_>,
    v: &mut Validation,
) -> Result<Vec<Diagnostic>, RaError> {
    let snapshot_backed = state.snapshot_mirrors.contains_key(&ctx.root);
    if snapshot_backed && !ctx.deleted.is_empty() {
        return Err(RaError::Unsuitable(
            "snapshot deletes require Cargo validation".into(),
        ));
    }
    let cfg = RaConfig::from_env();
    let mirror = sync_mirror(
        state,
        &ctx.root,
        &ctx.manifest_dir,
        &BTreeMap::new(),
        &BTreeSet::new(),
        "ra",
    )
    .map_err(|e| RaError::Unsuitable(format!("rust-analyzer base mirror: {e}")))?;
    // RA overlays only documents inside the workspace; an edited external path package would be
    // analysed at its on-disk version and could fast-reject a correct edit.
    let source_root = state
        .snapshot_mirrors
        .peek(&ctx.root)
        .map_or(ctx.root.as_path(), |m| m.source_root.as_path());
    if mirror.external_edited(source_root, ctx.projections, ctx.deleted) {
        return Err(RaError::Unsuitable(
            "the change edits a path dependency outside the nested workspace".into(),
        ));
    }
    let root = mirror.scratch.clone();
    if let Some(input) = stale_compile_time_input(ctx.projections, &mirror.paths, &root) {
        return Err(RaError::Unsuitable(format!(
            "compile-time input `{input}` differs from rust-analyzer's on-disk view; rustc checks it"
        )));
    }
    let manifest_hash = state.snapshot_mirrors.peek(&ctx.root).map_or_else(
        || sha256_hex(&fs::read(root.join("Cargo.toml")).unwrap_or_default()),
        |mirror| mirror.build_inputs_key.clone(),
    );
    // `cfg(test)` is sticky per warm daemon: once it analyses test code, keep it for lib-only
    // calls too (a stricter superset view), instead of restarting a cold daemon every time calls
    // alternate between test and non-test edits.
    let key_for = |tests: bool| format!("{}|all_targets={tests}", root.display());
    let ra_tests = ctx.all_targets
        || state
            .ra
            .as_ref()
            .is_some_and(|slot| slot.key == key_for(true));
    let key = key_for(ra_tests);
    let spawn = |state: &mut CheckState, key: &str, hash: &str| -> Result<(), RaError> {
        let bin = ra_daemon::locate_rust_analyzer(&cargo_bin(), &ctx.manifest_dir);
        let target = ctx.target_dir.join("rust-analyzer");
        let daemon = RaDaemon::spawn(
            &bin,
            &root,
            &ra_daemon::init_options(&target, ra_tests),
            hash.to_string(),
            &cfg,
        )?;
        state.ra = Some(RaSlot {
            key: key.to_string(),
            daemon,
        });
        Ok(())
    };
    if let Some(slot) = state.ra.take() {
        if slot.key == key && slot.daemon.manifest_hash == manifest_hash {
            state.ra = Some(slot);
        } else {
            let same_crate = slot.key == key;
            slot.daemon.shutdown();
            if same_crate {
                // Manifest / crate-graph change: restart now so it warms while rustc answers.
                spawn(state, &key, &manifest_hash)?;
                return Err(RaError::NotReady(
                    "manifest changed (new crate graph); daemon restarted".into(),
                ));
            }
        }
    }
    if state.ra.is_none() {
        spawn(state, &key, &manifest_hash)?;
    }
    let Some(slot) = state.ra.as_mut() else {
        return Err(RaError::Fault("daemon slot vanished".into()));
    };
    let d = &mut slot.daemon;
    v.ra_pid = Some(d.pid());

    // RA's view = on-disk base mirror + open overlays for every projected file that differs.
    let mut want: BTreeMap<String, String> = BTreeMap::new();
    let mut files: Vec<String> = Vec::new();
    for (path, p) in ctx.projections {
        if !import::is_rs_path(path) {
            continue;
        }
        let Some(rel) = mirror.paths.to_mirror(path) else {
            continue;
        };
        if snapshot_backed
            || fs::read_to_string(root.join(&rel)).ok().as_deref() != Some(p.text.as_str())
        {
            want.insert(rel.clone(), p.text.clone());
        }
        if ctx.all_targets || !is_aux_target_file(&rel) {
            files.push(rel);
        }
    }
    let mut base = |rel: &str| fs::read_to_string(root.join(rel)).ok();

    let result = d
        .wait_ready()
        .and_then(|()| d.diagnostics(&want, &mut base, &files, &cfg));
    v.ra_requests = Some(d.requests);
    v.ra_open_docs = Some(d.vfs.open_count());
    v.ra_stale_discarded = Some(d.stale_discarded);
    let healthy = d.health_ok();
    let health = d.health_summary();
    let budget = d.over_budget(&cfg);
    v.ra_rss_kib = d.last_rss_kib;
    match &result {
        Err(RaError::Fault(_)) => {
            state.ra = None; // Drop kills + reaps the child
        }
        _ => {
            if let Some(reason) = budget
                && let Some(slot) = state.ra.take()
            {
                slot.daemon.shutdown();
                v.note = Some(format!("rust-analyzer recycled: {reason}"));
            }
        }
    }
    let per_file = result?;
    if !healthy {
        return Err(RaError::Unsuitable(format!(
            "rust-analyzer health is `{health}`"
        )));
    }

    let mut diags = Vec::new();
    let mut untrusted = BTreeSet::new();
    for (rel, items) in per_file {
        let path = mirror.paths.to_snapshot(&rel);
        for item in items {
            if item["severity"].as_i64() != Some(1) {
                continue;
            }
            let code = match &item["code"] {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            };
            if !ra_code_trusted(&code) {
                untrusted.insert(if code.is_empty() {
                    "<none>".into()
                } else {
                    code.clone()
                });
                continue;
            }
            let line = u32::try_from(item["range"]["start"]["line"].as_u64().unwrap_or(0))
                .unwrap_or(u32::MAX - 1)
                + 1;
            let msg = item["message"].as_str().unwrap_or("").replace('\n', " ");
            let message = format!("error[{code}]: {msg} (rust-analyzer, {path}:{line})");
            match (ctx.projections.get(&path), ctx.ctr_of_path.get(&path)) {
                (Some(p), Some(cid)) => {
                    let column = item["range"]["start"]["character"]
                        .as_u64()
                        .and_then(|n| usize::try_from(n).ok());
                    let (sid, l) = column.map_or_else(
                        || locate(p, cid, line),
                        |column| crate::project::locate_utf16(p, cid, line, column),
                    );
                    diags.push(diag(&sid, l, message, None));
                }
                _ => diags.push(diag(CRATE_SYM, line, message, None)),
            }
        }
    }
    if !untrusted.is_empty() {
        return Err(RaError::Unsuitable(format!(
            "rust-analyzer-specific error diagnostics {untrusted:?}"
        )));
    }
    Ok(diags)
}
