//! Direct `rustc` engine: capture the exact `rustc` invocation Cargo uses for every primary unit
//! once (this very binary acts as `RUSTC_WRAPPER`), then replay `rustc` directly on warm edits —
//! no `cargo` process, no manifest/lockfile resolution, no fingerprint walk — for the same
//! `StaticSound` verdict, borrowck included.
//!
//! `invDirectRustcCoherent`: a captured invocation is only replayed while its dependency
//! fingerprint (mirror `Cargo.toml` / `Cargo.lock` / cargo config, the `rustc` binary, every
//! dependency artifact Cargo reported for the capture build, every non-local `--extern`, every
//! `-L` dir and `OUT_DIR`, every crate root) is identical to the one recorded at capture time.
//! Any drift, any crate-loader error, any unexpected exit drops the entry and re-captures through
//! a real `cargo check`.
//!
//! Primary proc-macro crates: the unit that LINKS a proc-macro (`--crate-type proc-macro`,
//! `--emit=…link`) is "pinned": never replayed, dependents keep loading the captured `.dylib`, and
//! the content of every source its dep-info lists (plus its `Cargo.toml`) is part of the
//! fingerprint. Editing the proc-macro crate therefore re-captures through cargo, while edits to
//! the crates that only USE it replay directly. A proc-macro linking another primary unit, or one
//! without readable dep-info, is never cached.

use crate::check::compiler_path;
use crate::model::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// When set, this binary runs as a `RUSTC_WRAPPER` and records primary-unit invocations here.
pub(crate) const CAPTURE_ENV: &str = "SACE_RS_CAPTURE_OUT";

/// Bounded flag cache: one entry per (scratch mirror, target set); LRU eviction above this.
pub(crate) const MAX_FLAG_CACHE: usize = 16;

/// Never replayed: wrapper plumbing and jobserver handles that only exist inside a cargo run.
const STRIPPED_ENV: &[&str] = &[
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    CAPTURE_ENV,
    "CARGO_MAKEFLAGS",
    "MAKEFLAGS",
    "MFLAGS",
];

/// rustc errors that mean "the dependency artifacts on disk no longer match the captured flags".
const LOADER_ERROR_CODES: &[&str] = &[
    "E0460", "E0461", "E0462", "E0463", "E0464", "E0514", "E0519", "E0523", "E0786",
];

/// One exact `rustc` invocation recorded by the wrapper.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Invocation {
    pub rustc: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
}

impl Invocation {
    /// Every value of `flag`, given either as `flag value` or `flag=value`.
    fn values(&self, flag: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut it = self.args.iter();
        while let Some(a) = it.next() {
            if a == flag {
                if let Some(v) = it.next() {
                    out.push(v.as_str());
                }
            } else if let Some(v) = a.strip_prefix(flag).and_then(|r| r.strip_prefix('=')) {
                out.push(v);
            }
        }
        out
    }

    pub(crate) fn crate_name(&self) -> Option<&str> {
        self.values("--crate-name").first().copied()
    }

    fn extra_filename(&self) -> &str {
        self.values("-C")
            .into_iter()
            .find_map(|v| v.strip_prefix("extra-filename="))
            .unwrap_or("")
    }

    fn out_dir(&self) -> Option<&str> {
        self.values("--out-dir").first().copied()
    }

    /// `--extern name=path` pairs (bare `--extern name` sysroot crates are skipped).
    pub(crate) fn externs(&self) -> Vec<(&str, &str)> {
        self.values("--extern")
            .into_iter()
            .filter_map(|v| v.split_once('='))
            .collect()
    }

    /// `-L [kind=]path` search directories.
    fn lib_dirs(&self) -> Vec<&str> {
        self.values("-L")
            .into_iter()
            .map(|v| v.split_once('=').map_or(v, |(_, p)| p))
            .collect()
    }

    /// The positional crate-root source file.
    pub(crate) fn crate_root(&self) -> Option<&str> {
        let mut prev: Option<&str> = None;
        for a in &self.args {
            if !a.starts_with('-')
                && crate::import::is_rs_path(a)
                && !matches!(prev, Some("-o" | "--out-dir"))
            {
                return Some(a);
            }
            prev = Some(a);
        }
        None
    }

    /// Library artifacts this unit writes into its `--out-dir` (what dependents `--extern`).
    pub(crate) fn outputs(&self) -> Vec<String> {
        let (Some(dir), Some(name)) = (self.out_dir(), self.crate_name()) else {
            return Vec::new();
        };
        let extra = self.extra_filename();
        ["rmeta", "rlib"]
            .iter()
            .map(|ext| {
                compiler_path(
                    &Path::new(dir)
                        .join(format!("lib{name}{extra}.{ext}"))
                        .to_string_lossy(),
                )
            })
            .collect()
    }

    /// The unit that links a proc-macro crate's `.dylib` (`--crate-type proc-macro` with a `link`
    /// emit). Pinned: not replayed while the sources its dep-info lists are unchanged.
    pub(crate) fn is_pinned_proc_macro(&self) -> bool {
        self.values("--crate-type").contains(&"proc-macro")
            && self
                .values("--emit")
                .iter()
                .any(|e| e.split(',').any(|kind| kind == "link"))
    }

    /// Dynamic libraries a pinned proc-macro unit may write (what dependents `--extern`).
    pub(crate) fn pinned_outputs(&self) -> Vec<String> {
        if !self.is_pinned_proc_macro() {
            return Vec::new();
        }
        let (Some(dir), Some(name)) = (self.out_dir(), self.crate_name()) else {
            return Vec::new();
        };
        // Proc macros are always loaded by the host compiler.
        let filename = format!(
            "{}{name}{}{}",
            std::env::consts::DLL_PREFIX,
            self.extra_filename(),
            std::env::consts::DLL_SUFFIX,
        );
        vec![compiler_path(
            &Path::new(dir).join(filename).to_string_lossy(),
        )]
    }

    /// The dep-info file rustc writes for this unit (`<out-dir>/<name><extra>.d`).
    fn dep_info(&self) -> Option<PathBuf> {
        let (dir, name) = (self.out_dir()?, self.crate_name()?);
        Some(Path::new(dir).join(format!("{name}{}.d", self.extra_filename())))
    }

    /// A real crate unit of a primary package (not a build script, not a `--print` probe).
    pub(crate) fn is_primary_unit(&self) -> bool {
        match self.crate_name() {
            Some(n) => n != "___" && !n.starts_with("build_script_") && self.crate_root().is_some(),
            None => false,
        }
    }

    /// Redirect local outputs and let rustc find replayed crates through both direct
    /// `--extern` flags and transitive dependency lookup.
    pub(crate) fn direct_args(
        &self,
        out_dir: &Path,
        remap: &BTreeMap<String, String>,
    ) -> Vec<String> {
        let mut out = Vec::with_capacity(self.args.len() + 2);
        if !remap.is_empty() {
            out.push("-L".to_string());
            out.push(format!("dependency={}", out_dir.display()));
        }
        let mut it = self.args.iter();
        while let Some(a) = it.next() {
            if a == "--out-dir" {
                out.push(a.clone());
                if it.next().is_some() {
                    out.push(out_dir.to_string_lossy().to_string());
                }
            } else if a.starts_with("--out-dir=") {
                out.push(format!("--out-dir={}", out_dir.to_string_lossy()));
            } else if a == "--extern" {
                out.push(a.clone());
                if let Some(v) = it.next() {
                    match v.split_once('=') {
                        Some((name, p)) => {
                            if let Some(mapped) = remap.get(&compiler_path(p)) {
                                out.push(format!("{name}={mapped}"));
                            } else {
                                out.push(v.clone());
                            }
                        }
                        None => out.push(v.clone()),
                    }
                }
            } else {
                out.push(a.clone());
            }
        }
        out
    }
}

/// `RUSTC_WRAPPER` entry point: `sace-adapter-rs <rustc> <args...>` with `SACE_RS_CAPTURE_OUT`
/// set. Records the invocation of every primary unit, then runs the real `rustc` unchanged so
/// Cargo finishes the build (dependencies included) exactly as it would have.
pub(crate) fn wrapper_main(capture_dir: &Path, args: &[OsString]) -> i32 {
    let rustc = &args[1];
    let rest = &args[2..];
    if std::env::var_os("CARGO_PRIMARY_PACKAGE").is_some()
        && let Some(inv) = invocation_from_env(rustc, rest)
        && inv.is_primary_unit()
        && let Err(e) = record(capture_dir, &inv)
    {
        // Not fatal: the adapter sees no capture and simply stays on `cargo check`.
        eprintln!("sace-adapter-rs: could not record rustc invocation: {e}");
    }
    match sace_host::command(rustc).args(rest).status() {
        Ok(s) => s.code().unwrap_or(101),
        Err(e) => {
            eprintln!(
                "sace-adapter-rs: failed to exec rustc `{}`: {e}",
                rustc.to_string_lossy()
            );
            101
        }
    }
}

fn invocation_from_env(rustc: &OsString, rest: &[OsString]) -> Option<Invocation> {
    let args: Option<Vec<String>> = rest.iter().map(|a| a.to_str().map(String::from)).collect();
    let env = captured_env(std::env::vars_os())?;
    Some(Invocation {
        rustc: rustc.to_str()?.to_string(),
        args: args?,
        cwd: std::env::current_dir().ok()?.to_str()?.to_string(),
        env,
    })
}

fn record(dir: &Path, inv: &Invocation) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let name = format!(
        "{}{}-{}",
        inv.crate_name().unwrap_or("unit"),
        inv.extra_filename(),
        std::process::id()
    );
    let tmp = dir.join(format!("{name}.tmp"));
    let bytes = serde_json::to_vec(inv).map_err(|e| e.to_string())?;
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    fs::rename(&tmp, dir.join(format!("{name}.json"))).map_err(|e| e.to_string())
}

/// Read every recorded invocation from a capture dir, deduplicated and dependency-ordered.
pub(crate) fn read_captures(dir: &Path) -> Result<Vec<Invocation>, String> {
    let mut files: Vec<PathBuf> = match fs::read_dir(dir) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect(),
        Err(_) => return Ok(Vec::new()),
    };
    files.sort();
    let mut units: Vec<Invocation> = Vec::new();
    for f in files {
        let bytes = fs::read(&f).map_err(|e| format!("read {}: {e}", f.display()))?;
        let inv: Invocation = serde_json::from_slice(&bytes)
            .map_err(|e| format!("bad capture {}: {e}", f.display()))?;
        if !units.contains(&inv) {
            units.push(inv);
        }
    }
    topo_sort(units)
}

/// Order units so every local `--extern` producer runs before its consumers.
pub(crate) fn topo_sort(units: Vec<Invocation>) -> Result<Vec<Invocation>, String> {
    let mut producer: BTreeMap<String, usize> = BTreeMap::new();
    for (i, u) in units.iter().enumerate() {
        for o in u.outputs() {
            producer.insert(o, i);
        }
    }
    let deps: Vec<BTreeSet<usize>> = units
        .iter()
        .enumerate()
        .map(|(i, u)| {
            u.externs()
                .iter()
                .filter_map(|(_, p)| producer.get(&compiler_path(p)).copied())
                .filter(|j| *j != i)
                .collect()
        })
        .collect();
    let mut done: BTreeSet<usize> = BTreeSet::new();
    let mut order = Vec::with_capacity(units.len());
    while order.len() < units.len() {
        let next = (0..units.len())
            .find(|i| !done.contains(i) && deps[*i].iter().all(|d| done.contains(d)))
            .ok_or("cyclic --extern graph between captured units")?;
        done.insert(next);
        order.push(next);
    }
    let mut slots: Vec<Option<Invocation>> = units.into_iter().map(Some).collect();
    Ok(order.into_iter().filter_map(|i| slots[i].take()).collect())
}

fn stat_line(p: &Path) -> String {
    match fs::metadata(p) {
        Ok(m) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            format!("{}|{}|{mtime}\n", p.display(), m.len())
        }
        Err(_) => format!("{}|missing\n", p.display()),
    }
}

fn content_line(p: &Path) -> String {
    match fs::read(p) {
        Ok(b) => format!("{}|{}\n", p.display(), sha256_hex(&b)),
        Err(_) => format!("{}|missing\n", p.display()),
    }
}

/// Every source file a pinned proc-macro unit was compiled from, read from its dep-info (paths
/// resolved against the unit's cwd). `Err` when the dep-info is missing or lists nothing: the
/// pinned `.dylib` could then go stale unnoticed, so the capture must not be cached.
pub(crate) fn proc_macro_sources(u: &Invocation) -> Result<Vec<PathBuf>, String> {
    let d = u.dep_info().ok_or_else(|| {
        format!(
            "proc-macro `{}` has no dep-info path",
            u.crate_name().unwrap_or("?")
        )
    })?;
    let text =
        fs::read_to_string(&d).map_err(|e| format!("proc-macro dep-info {}: {e}", d.display()))?;
    // Every dependency gets its own empty phony rule (`path:`); `#` lines are env / checksum notes.
    let mut out: Vec<PathBuf> = text
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.strip_suffix(':'))
        .map(|p| Path::new(&u.cwd).join(p.replace("\\ ", " ")))
        .collect();
    out.sort();
    out.dedup();
    if out.is_empty() {
        return Err(format!(
            "proc-macro dep-info {} lists no sources",
            d.display()
        ));
    }
    Ok(out)
}

/// The dependency fingerprint (`invDirectRustcCoherent`). Local unit outputs are excluded (they are
/// redirected to the scratch out dir and change by design); source files are excluded (they ARE
/// the edit being checked); everything a unit links against or is configured by is included.
pub(crate) fn fingerprint(
    mirror: &Path,
    units: &[Invocation],
    dep_artifacts: &BTreeSet<String>,
) -> String {
    let local: BTreeSet<String> = units.iter().flat_map(Invocation::outputs).collect();
    let mut s = String::new();
    for f in [
        "Cargo.toml",
        "Cargo.lock",
        ".cargo/config.toml",
        ".cargo/config",
        // The ancestor config mirrored one level up (`check::sync_ancestor_config`).
        "../.cargo/config.toml",
    ] {
        s.push_str(&content_line(&mirror.join(f)));
    }
    let mut stats: BTreeSet<String> = dep_artifacts
        .iter()
        .filter(|p| !local.contains(*p))
        .cloned()
        .collect();
    for u in units {
        _ = writeln!(
            s,
            "unit {}",
            sha256_hex(&serde_json::to_vec(u).unwrap_or_default())
        );
        stats.insert(u.rustc.clone());
        for (_, p) in u.externs() {
            if !local.contains(&compiler_path(p)) {
                stats.insert(p.to_string());
            }
        }
        for d in u.lib_dirs() {
            // Directory existence only: its mtime moves whenever ANY crate sharing the target dir
            // is built, which says nothing about this unit's inputs (those are stat'ed above).
            let ok = Path::new(d).is_dir();
            _ = writeln!(s, "L {d}|{ok}");
        }
        if let Some(root) = u.crate_root() {
            let p = Path::new(&u.cwd).join(root);
            _ = writeln!(s, "root {}|{}", p.display(), p.is_file());
        }
        if let Some(out) = u.env.get("OUT_DIR") {
            _ = writeln!(s, "OUT_DIR {out}|{}", Path::new(out).is_dir());
        }
        match build_script_inputs(u) {
            Ok(paths) => {
                for p in paths {
                    stat_tree(&p, &mut stats);
                }
            }
            Err(e) => _ = writeln!(s, "unsafe {e}"),
        }
        if u.is_pinned_proc_macro() {
            // Content, not mtimes: the mirror's overlay files are re-touched before captures.
            match proc_macro_sources(u) {
                Ok(paths) => {
                    for p in paths {
                        _ = write!(s, "pm {}", content_line(&p));
                    }
                }
                Err(e) => _ = writeln!(s, "unsafe {e}"),
            }
            if let Some(dir) = u.env.get("CARGO_MANIFEST_DIR") {
                _ = write!(s, "pm {}", content_line(&Path::new(dir).join("Cargo.toml")));
            }
        }
    }
    for p in &stats {
        s.push_str(&stat_line(Path::new(p)));
    }
    sha256_hex(s.as_bytes())
}

/// `p` plus, for a directory, every file below it (cargo's `rerun-if-changed` semantics).
fn stat_tree(p: &Path, stats: &mut BTreeSet<String>) {
    stats.insert(p.to_string_lossy().to_string());
    if !p.is_dir() {
        return;
    }
    let mut stack = vec![p.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let path = ent.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                stats.insert(path.to_string_lossy().to_string());
            }
        }
    }
}

/// The files whose change makes cargo re-run a primary package's build script, read from the
/// build script's `output` next to `OUT_DIR`. `Err` when cargo would re-run it on ANY package
/// edit (no `rerun-if-*` directive) — replay can never reproduce that, so it must not be cached.
pub(crate) fn build_script_inputs(u: &Invocation) -> Result<Vec<PathBuf>, String> {
    let Some(out_dir) = u.env.get("OUT_DIR") else {
        return Ok(Vec::new());
    };
    let output = Path::new(out_dir)
        .parent()
        .map(|d| d.join("output"))
        .ok_or_else(|| format!("OUT_DIR `{out_dir}` has no parent"))?;
    let text = fs::read_to_string(&output)
        .map_err(|e| format!("build script output {}: {e}", output.display()))?;
    let pkg = PathBuf::from(u.env.get("CARGO_MANIFEST_DIR").unwrap_or(&u.cwd));
    let mut directives = 0usize;
    let mut paths = vec![output.clone()];
    for line in text.lines() {
        let Some(rest) = line
            .strip_prefix("cargo::")
            .or_else(|| line.strip_prefix("cargo:"))
        else {
            continue;
        };
        if let Some(p) = rest.strip_prefix("rerun-if-changed=") {
            directives += 1;
            paths.push(pkg.join(p));
        } else if rest.starts_with("rerun-if-env-changed=") {
            directives += 1; // the environment is part of the captured invocation
        }
    }
    if directives == 0 {
        return Err(format!(
            "build script of `{}` has no rerun-if directive (cargo re-runs it on every package edit)",
            u.crate_name().unwrap_or("?")
        ));
    }
    Ok(paths)
}

/// Replay is only sound if every `--extern` is another captured unit's redirected output, a
/// pinned proc-macro's `.dylib` (its sources fingerprinted by content), or a dependency artifact
/// cargo reported for the capture (anything else would be linked stale), and no build script
/// needs re-running. A pinned proc-macro must not link another primary unit: replay never
/// rebuilds its `.dylib`, so an edit to that unit would leave the macro stale.
pub(crate) fn replay_safe(
    units: &[Invocation],
    dep_artifacts: &BTreeSet<String>,
) -> Result<(), String> {
    let local: BTreeSet<String> = units.iter().flat_map(Invocation::outputs).collect();
    let pinned: BTreeSet<String> = units.iter().flat_map(Invocation::pinned_outputs).collect();
    for u in units {
        let macro_unit = u.is_pinned_proc_macro();
        for (name, p) in u.externs() {
            let key = compiler_path(p);
            if macro_unit && (local.contains(&key) || pinned.contains(&key)) {
                return Err(format!(
                    "proc-macro `{}` links the workspace unit {name}={p}",
                    u.crate_name().unwrap_or("?")
                ));
            }
            if !local.contains(&key) && !pinned.contains(&key) && !dep_artifacts.contains(&key) {
                return Err(format!(
                    "--extern {name}={p} is neither a replayed unit nor a reported dependency"
                ));
            }
        }
        build_script_inputs(u)?;
        if macro_unit {
            proc_macro_sources(u)?;
        }
    }
    Ok(())
}

/// Every dependency artifact a capture build reported (`compiler-artifact` lines, fresh or not),
/// excluding the primary units themselves (every package under `mirror`: a `--workspace` capture).
#[cfg(test)]
pub(crate) fn dependency_artifacts(cargo_stdout: &str, mirror: &Path) -> BTreeSet<String> {
    dependency_artifacts_by(cargo_stdout, |m| m.starts_with(mirror))
}

/// [`dependency_artifacts`] where `is_primary(manifest_path)` decides which packages are primary
/// (a `-p` capture: workspace members outside the selection are ordinary dependencies).
pub(crate) fn dependency_artifacts_by(
    cargo_stdout: &str,
    is_primary: impl Fn(&Path) -> bool,
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in cargo_stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v["reason"].as_str() != Some("compiler-artifact") {
            continue;
        }
        let primary = v["manifest_path"]
            .as_str()
            .is_some_and(|m| is_primary(Path::new(m)));
        let build_script = v["target"]["kind"]
            .as_array()
            .is_some_and(|k| k.iter().any(|x| x == "custom-build"));
        if primary && !build_script {
            continue;
        }
        for f in v["filenames"].as_array().into_iter().flatten() {
            if let Some(f) = f.as_str() {
                out.insert(compiler_path(f));
            }
        }
    }
    out
}

/// True if Cargo reported any primary unit as `fresh` (it did not run rustc, so it is missing
/// from the capture and the capture must not be trusted).
#[cfg(test)]
pub(crate) fn capture_incomplete(cargo_stdout: &str, mirror: &Path) -> bool {
    capture_incomplete_by(cargo_stdout, |m| m.starts_with(mirror))
}

/// [`capture_incomplete`] with an explicit primary-package predicate over `manifest_path`.
pub(crate) fn capture_incomplete_by(
    cargo_stdout: &str,
    is_primary: impl Fn(&Path) -> bool,
) -> bool {
    cargo_stdout.lines().any(|line| {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        v["reason"].as_str() == Some("compiler-artifact")
            && v["fresh"].as_bool() == Some(true)
            && v["manifest_path"]
                .as_str()
                .is_some_and(|m| is_primary(Path::new(m)))
            && !v["target"]["kind"]
                .as_array()
                .is_some_and(|k| k.iter().any(|x| x == "custom-build"))
    })
}

/// Replay every captured unit (except pinned proc-macros) with `rustc` directly. Returns rustc's JSON diagnostics (all
/// levels; the caller maps errors), or `Err` when the flags must be considered stale.
pub(crate) fn run_direct(units: &[Invocation], out_dir: &Path) -> Result<Vec<Value>, String> {
    // This scratch directory is shared by different captured unit sets. Only the
    // current replay's artifacts should be visible to the transitive crate loader.
    match fs::remove_dir_all(out_dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("remove {}: {e}", out_dir.display())),
    }
    fs::create_dir_all(out_dir).map_err(|e| format!("mkdir {}: {e}", out_dir.display()))?;
    let mut remap: BTreeMap<String, String> = BTreeMap::new();
    for u in units {
        for o in u.outputs() {
            if let Some(name) = Path::new(&o).file_name() {
                remap.insert(o.clone(), out_dir.join(name).to_string_lossy().to_string());
            }
        }
    }
    let mut failed: BTreeSet<String> = BTreeSet::new();
    let mut messages = Vec::new();
    // Pinned proc-macros keep their captured `.dylib` (sources fingerprinted by content).
    for u in units.iter().filter(|u| !u.is_pinned_proc_macro()) {
        if u.externs()
            .iter()
            .any(|(_, p)| failed.contains(&compiler_path(p)))
        {
            // Cargo never starts a unit whose local dependency failed; neither do we.
            failed.extend(u.outputs());
            continue;
        }
        let out = crate::check::background_command(&u.rustc)
            .args(u.direct_args(out_dir, &remap))
            .current_dir(&u.cwd)
            .env_clear()
            .envs(&u.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("failed to spawn `{}`: {e}", u.rustc))?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut errors = 0usize;
        for line in stderr.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if v.get("$message_type")
                .and_then(Value::as_str)
                .is_some_and(|t| t != "diagnostic")
                || v.get("level").is_none()
            {
                continue;
            }
            if v["level"].as_str().is_some_and(|l| l.starts_with("error")) {
                errors += 1;
                if let Some(code) = v["code"]["code"].as_str()
                    && LOADER_ERROR_CODES.contains(&code)
                {
                    return Err(format!(
                        "rustc {code} (crate loader): dependency artifacts changed under the captured flags"
                    ));
                }
            }
            messages.push(v);
        }
        if !out.status.success() {
            if errors == 0 {
                let tail: Vec<&str> = stderr.lines().rev().take(8).collect();
                return Err(format!(
                    "rustc exited with {} without an error diagnostic: {}",
                    out.status,
                    tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
                ));
            }
            failed.extend(u.outputs());
        }
    }
    Ok(messages)
}

/// One cached capture.
#[derive(Debug, Clone)]
pub(crate) struct Captured {
    pub units: Vec<Invocation>,
    pub dep_artifacts: BTreeSet<String>,
    pub fingerprint: String,
    last_used: u64,
}

/// Bounded LRU of captured flags (`MAX_FLAG_CACHE` entries, so RAM stays O(1)).
#[derive(Debug, Default)]
pub(crate) struct FlagCache {
    entries: BTreeMap<String, Captured>,
    tick: u64,
}

impl FlagCache {
    pub(crate) fn get(&mut self, key: &str) -> Option<Captured> {
        self.tick += 1;
        let t = self.tick;
        self.entries.get_mut(key).map(|e| {
            e.last_used = t;
            e.clone()
        })
    }

    pub(crate) fn insert(
        &mut self,
        key: String,
        units: Vec<Invocation>,
        dep_artifacts: BTreeSet<String>,
        fingerprint: String,
    ) {
        self.tick += 1;
        self.entries.insert(
            key,
            Captured {
                units,
                dep_artifacts,
                fingerprint,
                last_used: self.tick,
            },
        );
        while self.entries.len() > MAX_FLAG_CACHE {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    pub(crate) fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }
}

// The capture format stores Unicode strings. Fall back to Cargo when the inherited
// environment cannot be replayed exactly.
fn captured_env(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Option<BTreeMap<String, String>> {
    vars.into_iter()
        .filter(|(key, _)| !key.to_str().is_some_and(|key| STRIPPED_ENV.contains(&key)))
        .map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod proc_macro_tests;
