//! Data-safe, target-scoped, cross-platform `cargo xtask install` (#352).
//!
//! Builds the full SACE binary set (`sace`, `sgp`, `sace-server`, `sace-hammer`, plus
//! `sace-adapter-rs` with `--with-adapters`), takes a verified pre-swap backup of `*.sace.db*`
//! and `registry.json` when `--data-dir` is given, swaps binaries atomically with automatic
//! rollback on failure, sweeps orphaned `sace-*` artifacts from `target/` and retired/leftover
//! files from `--bin-dir`, and optionally cleans `<SACE_HOME>/sgp-sessions/*.json`.

mod report;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use report::extract_json_top_level_string;
use report::{default_bin_dir_from, write_install_manifest};
pub(crate) use report::{
    format_report_human, format_report_json, parse_args, plan_session_cleanup,
};

use std::collections::BTreeSet;
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{Result, repo_root};

const CORE_BINS: [&str; 4] = ["sace", "sgp", "sace-server", "sace-hammer"];
const RS_ADAPTER_BIN: &str = "sace-adapter-rs";
const MANIFEST_FILE: &str = ".sace-install.json";
const ROLLBACK_DIR: &str = ".sace-rollback";
const SESSIONS_DIR: &str = "sgp-sessions";
const FNV1A_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Cargo build profile for `cargo xtask install`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Profile {
    #[default]
    Release,
    Debug,
}

fn profile_str(profile: Profile) -> &'static str {
    match profile {
        Profile::Release => "release",
        Profile::Debug => "debug",
    }
}

/// Parsed CLI options for `cargo xtask install`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flag struct directly mirrors cargo xtask install boolean switches"
)]
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct InstallArgs {
    pub(crate) bin_dir: Option<PathBuf>,
    pub(crate) profile: Profile,
    pub(crate) with_adapters: bool,
    pub(crate) service: Option<String>,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) origin: Option<String>,
    pub(crate) clean_sessions: bool,
    pub(crate) no_build: bool,
    pub(crate) dry_run: bool,
    pub(crate) json: bool,
    pub(crate) help: bool,
}

/// Injectable environment context so tests run deterministically without mutating host state.
#[derive(Debug, Clone)]
pub(crate) struct InstallContext {
    pub(crate) repo_root: PathBuf,
    pub(crate) target_dir: Option<PathBuf>,
    pub(crate) sace_home: PathBuf,
    pub(crate) epoch_s: u64,
    pub(crate) git_sha: String,
}

/// One binary scheduled to be installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BinarySpec {
    pub(crate) name: String,
    pub(crate) file_name: String,
    pub(crate) source: PathBuf,
    pub(crate) destination: PathBuf,
}

/// One installed binary recorded in `.sace-install.json` and the install summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstalledBinary {
    pub(crate) name: String,
    pub(crate) file_name: String,
    pub(crate) source: PathBuf,
    pub(crate) destination: PathBuf,
    pub(crate) size_bytes: u64,
    pub(crate) fnv1a_64: String,
}

/// Structured summary of an install run (or dry-run plan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstallReport {
    pub(crate) dry_run: bool,
    pub(crate) profile: Profile,
    pub(crate) git_sha: String,
    pub(crate) bin_dir: PathBuf,
    pub(crate) built_commands: Vec<String>,
    pub(crate) installed: Vec<InstalledBinary>,
    pub(crate) target_orphans: Vec<PathBuf>,
    pub(crate) bin_dir_leftovers: Vec<PathBuf>,
    pub(crate) backup_dir: Option<PathBuf>,
    pub(crate) backed_up_files: Vec<String>,
    pub(crate) service: Option<String>,
    pub(crate) sessions_removed: Vec<PathBuf>,
}

/// System service lifecycle hook (mocked in tests for deterministic rollback verification).
pub(crate) trait ServiceControl {
    fn stop(&mut self, unit: &str) -> Result;
    fn start(&mut self, unit: &str) -> Result;
    fn is_active(&mut self, unit: &str) -> Result<bool>;
}

#[derive(Debug, Clone)]
struct RollbackItem {
    file_name: String,
    existed: bool,
    executable: bool,
}

fn run_systemctl(args: &[&str], unit: &str) -> Result<String> {
    #[cfg(target_os = "linux")]
    {
        let _ = unit;
        let out = sace_host::program_command("systemctl", None)
            .args(args)
            .output()
            .map_err(|e| format!("failed to start `systemctl {}`: {e}", args.join(" ")))?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
        }
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        };
        Err(format!(
            "`systemctl {}` failed ({}){suffix}",
            args.join(" "),
            out.status
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        Err(format!(
            "--service `{unit}` requires Linux systemd (`systemctl --user`); unsupported on {}",
            env::consts::OS
        ))
    }
}

/// Real `systemctl --user` implementation on Linux; returns an explicit error on other OSes.
#[derive(Debug, Default)]
struct SystemdUserService;

impl ServiceControl for SystemdUserService {
    fn stop(&mut self, unit: &str) -> Result {
        run_systemctl(&["--user", "stop", unit], unit).map(|_| ())
    }
    fn start(&mut self, unit: &str) -> Result {
        run_systemctl(&["--user", "start", unit], unit).map(|_| ())
    }
    fn is_active(&mut self, unit: &str) -> Result<bool> {
        #[cfg(target_os = "linux")]
        {
            let out = sace_host::program_command("systemctl", None)
                .args(["--user", "is-active", unit])
                .output()
                .map_err(|e| format!("failed to run `systemctl --user is-active {unit}`: {e}"))?;
            Ok(out.status.success() && String::from_utf8_lossy(&out.stdout).trim() == "active")
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(format!(
                "--service `{unit}` requires Linux systemd (`systemctl --user`); unsupported on {}",
                env::consts::OS
            ))
        }
    }
}

fn short_sha(sha: &str) -> String {
    let clean: String = sha
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(12)
        .collect();
    if clean.is_empty() {
        "unknown".to_string()
    } else {
        clean
    }
}

/// Parse explicit `[[bin]]` names (or implicit `[package] name` when `src/main.rs` exists).
pub(crate) fn parse_manifest_bins(toml: &str, has_default_main: bool) -> BTreeSet<String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Sec {
        Other,
        Package,
        Bin,
    }
    let (mut sec, mut pkg, mut autobins, mut bins) = (Sec::Other, None, true, BTreeSet::new());
    for raw in toml.lines() {
        let (mut in_quotes, mut escaped, mut end) = (false, false, raw.len());
        for (idx, ch) in raw.char_indices() {
            if escaped {
                escaped = false;
            } else if ch == '\\' && in_quotes {
                escaped = true;
            } else if ch == '"' {
                in_quotes = !in_quotes;
            } else if ch == '#' && !in_quotes {
                end = idx;
                break;
            }
        }
        let line = raw[..end].trim();
        if line == "[[bin]]" {
            sec = Sec::Bin;
        } else if line.starts_with('[') && line.ends_with(']') {
            let inner = line.trim_matches(|c| c == '[' || c == ']').trim();
            sec = if inner == "package" {
                Sec::Package
            } else {
                Sec::Other
            };
        } else if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            let quoted = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .filter(|s| !s.is_empty());
            match (sec, k) {
                (Sec::Bin, "name") if let Some(n) = quoted => {
                    bins.insert(n.to_string());
                }
                (Sec::Package, "name") => pkg = quoted.map(ToString::to_string),
                (Sec::Package, "autobins") if v == "false" => autobins = false,
                _ => {}
            }
        }
    }
    if bins.is_empty()
        && autobins
        && has_default_main
        && let Some(name) = pkg
    {
        bins.insert(name);
    }
    bins
}

/// Discover every active declared binary name across workspace and adapter manifests.
pub(crate) fn discover_declared_bins(repo_root: &Path) -> Result<BTreeSet<String>> {
    let mut manifests = Vec::new();
    for parent in ["crates", "adapters"] {
        let dir = repo_root.join(parent);
        if dir.is_dir() {
            for entry in fs::read_dir(&dir)
                .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
                .flatten()
            {
                let m = entry.path().join("Cargo.toml");
                if m.is_file() {
                    manifests.push(m);
                }
            }
        }
    }
    for extra in ["xtask/Cargo.toml", "Cargo.toml"] {
        let m = repo_root.join(extra);
        if m.is_file() {
            manifests.push(m);
        }
    }
    manifests.sort();
    let mut bins = BTreeSet::new();
    for manifest in manifests {
        let text = fs::read_to_string(&manifest)
            .map_err(|e| format!("cannot read {}: {e}", manifest.display()))?;
        let has_main = manifest
            .parent()
            .is_some_and(|d| d.join("src").join("main.rs").is_file());
        bins.extend(parse_manifest_bins(&text, has_main));
    }
    Ok(bins)
}

/// Find orphaned `sace-*` artifacts in `<target>/release` and `<target>/debug`.
pub(crate) fn find_target_orphans(
    target_dir: &Path,
    active_bins: &BTreeSet<String>,
) -> Result<Vec<PathBuf>> {
    if active_bins.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for profile in ["release", "debug"] {
        let dir = target_dir.join(profile);
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&dir)
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
            .flatten()
        {
            if entry.file_type().is_ok_and(|ft| !ft.is_dir())
                && let Some(name) = entry.file_name().to_str()
            {
                let stem = name
                    .strip_suffix(".exe")
                    .or_else(|| name.strip_suffix(".pdb"))
                    .or_else(|| name.strip_suffix(".d"))
                    .or_else(|| (!name.contains('.')).then_some(name));
                if stem.is_some_and(|s| s.starts_with("sace-") && !active_bins.contains(s)) {
                    out.push(entry.path());
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Find retired SACE binaries and stale install leftovers inside ONLY `bin_dir`.
pub(crate) fn find_bin_dir_leftovers(bin_dir: &Path) -> Result<Vec<PathBuf>> {
    if !bin_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(bin_dir)
        .map_err(|e| format!("cannot read {}: {e}", bin_dir.display()))?
        .flatten()
    {
        if entry.file_type().is_ok_and(|ft| !ft.is_dir())
            && let Some(name) = entry.file_name().to_str()
        {
            let retired = name.starts_with("sace-mcp");
            let temp = Path::new(name)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("new")
                        || ext.eq_ignore_ascii_case("old")
                        || ext.eq_ignore_ascii_case("bak")
                });
            let sace = name.starts_with("sace.")
                || name.starts_with("sace-")
                || name.starts_with("sgp.")
                || name.starts_with("sgp-");
            if retired || (temp && sace) {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Compute `(byte_len, fnv1a_64_hex)` streaming in 64 KiB chunks.
pub(crate) fn hash_file_fnv1a(path: &Path) -> Result<(u64, String)> {
    let file = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut buf = [0_u8; 8_192];
    let (mut hash, mut total) = (FNV1A_OFFSET, 0_u64);
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        for &byte in &buf[..read] {
            hash = (hash ^ u64::from(byte)).wrapping_mul(FNV1A_PRIME);
        }
    }
    Ok((total, format!("{hash:016x}")))
}

fn plan_data_backup(
    data_dir: &Path,
    epoch_s: u64,
    git_sha: &str,
) -> Result<(PathBuf, Vec<String>)> {
    if !data_dir.is_dir() {
        return Err(format!(
            "--data-dir `{}` does not exist or is not a directory",
            data_dir.display()
        ));
    }
    let backup_dir = data_dir
        .join("backups")
        .join(format!("install-{epoch_s}-{}", short_sha(git_sha)));
    let mut files = Vec::new();
    for entry in fs::read_dir(data_dir)
        .map_err(|e| format!("cannot read --data-dir {}: {e}", data_dir.display()))?
        .flatten()
    {
        if entry.file_type().is_ok_and(|ft| ft.is_file())
            && let Some(name) = entry.file_name().to_str()
            && (name == "registry.json" || name.contains(".sace.db"))
        {
            files.push(name.to_string());
        }
    }
    files.sort();
    Ok((backup_dir, files))
}

fn execute_data_backup(data_dir: &Path, backup_dir: &Path, files: &[String]) -> Result {
    fs::create_dir_all(backup_dir)
        .map_err(|e| format!("cannot create backup dir {}: {e}", backup_dir.display()))?;
    for name in files {
        let (src, dst) = (data_dir.join(name), backup_dir.join(name));
        fs::copy(&src, &dst).map_err(|e| {
            format!(
                "failed backing up {} to {}: {e}",
                src.display(),
                dst.display()
            )
        })?;
        let (src_size, src_hash) = hash_file_fnv1a(&src)?;
        let (dst_size, dst_hash) = hash_file_fnv1a(&dst)?;
        if src_size != dst_size || src_hash != dst_hash {
            return Err(format!("backup verification mismatch for `{name}`"));
        }
    }
    Ok(())
}

fn build_specs(
    args: &InstallArgs,
    ctx: &InstallContext,
    bin_dir: &Path,
) -> (Vec<BinarySpec>, Vec<String>) {
    let ws_target = ctx
        .target_dir
        .clone()
        .unwrap_or_else(|| ctx.repo_root.join("target"));
    let (profile, suffix) = (profile_str(args.profile), env::consts::EXE_SUFFIX);
    let rel = if args.profile == Profile::Release {
        " --release"
    } else {
        ""
    };
    let mut specs: Vec<BinarySpec> = CORE_BINS
        .iter()
        .map(|name| {
            let file_name = format!("{name}{suffix}");
            BinarySpec {
                name: (*name).to_string(),
                source: ws_target.join(profile).join(&file_name),
                destination: bin_dir.join(&file_name),
                file_name,
            }
        })
        .collect();
    let mut cmds = Vec::new();
    if !args.no_build {
        cmds.push(format!(
            "cargo build --locked{rel} -p sace-server --features hammer --bins"
        ));
    }
    if args.with_adapters {
        let adapter_target = ctx
            .target_dir
            .clone()
            .unwrap_or_else(|| ctx.repo_root.join("adapters").join("rs").join("target"));
        let file_name = format!("{RS_ADAPTER_BIN}{suffix}");
        specs.push(BinarySpec {
            name: RS_ADAPTER_BIN.to_string(),
            source: adapter_target.join(profile).join(&file_name),
            destination: bin_dir.join(&file_name),
            file_name,
        });
        if !args.no_build {
            cmds.push(format!("cargo build --locked{rel} (in adapters/rs)"));
        }
    }
    (specs, cmds)
}

fn run_builds(args: &InstallArgs, ctx: &InstallContext) -> Result {
    if args.no_build {
        return Ok(());
    }
    let run_one = |dir: &Path, extra: &[&str]| -> Result {
        let mut cmd_flags = vec!["build", "--locked"];
        if args.profile == Profile::Release {
            cmd_flags.push("--release");
        }
        cmd_flags.extend_from_slice(extra);
        let status = sace_host::program_command("cargo", None)
            .args(&cmd_flags)
            .current_dir(sace_host::plain_path(dir))
            .status()
            .map_err(|e| format!("failed to run `cargo {}`: {e}", cmd_flags.join(" ")))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "`cargo {}` in {} failed ({status})",
                cmd_flags.join(" "),
                dir.display()
            ))
        }
    };
    run_one(
        &ctx.repo_root,
        &["-p", "sace-server", "--features", "hammer", "--bins"],
    )?;
    if args.with_adapters {
        run_one(&ctx.repo_root.join("adapters").join("rs"), &[])?;
    }
    Ok(())
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

fn replace_file_atomic(staging: &Path, dst: &Path) -> Result {
    #[cfg(unix)]
    {
        fs::rename(staging, dst)
            .map_err(|e| format!("cannot atomically replace {}: {e}", dst.display()))
    }
    #[cfg(not(unix))]
    {
        if dst.exists() {
            let old = sibling_with_suffix(dst, ".old");
            let _ = fs::remove_file(&old);
            fs::rename(dst, &old)
                .map_err(|e| format!("cannot move {} to {}: {e}", dst.display(), old.display()))?;
            if let Err(e) = fs::rename(staging, dst) {
                let _ = fs::rename(&old, dst);
                return Err(format!(
                    "cannot move {} into {}: {e}",
                    staging.display(),
                    dst.display()
                ));
            }
            let _ = fs::remove_file(&old);
            Ok(())
        } else {
            fs::rename(staging, dst).map_err(|e| {
                format!(
                    "cannot move {} into {}: {e}",
                    staging.display(),
                    dst.display()
                )
            })
        }
    }
}

fn install_file_atomic(src: &Path, dst: &Path, executable: bool) -> Result {
    let staging = sibling_with_suffix(dst, ".new");
    fs::copy(src, &staging).map_err(|e| {
        format!(
            "cannot stage {} to {}: {e}",
            src.display(),
            staging.display()
        )
    })?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt as _;
        if let Err(e) = fs::set_permissions(&staging, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&staging);
            return Err(format!("cannot chmod 0755 {}: {e}", staging.display()));
        }
    }
    #[cfg(not(unix))]
    let _ = executable;
    if let Err(e) = replace_file_atomic(&staging, dst) {
        let _ = fs::remove_file(&staging);
        return Err(e);
    }
    Ok(())
}

fn stage_rollback(bin_dir: &Path, specs: &[BinarySpec]) -> Result<(PathBuf, Vec<RollbackItem>)> {
    let rollback_dir = bin_dir.join(ROLLBACK_DIR);
    if rollback_dir.exists() {
        fs::remove_dir_all(&rollback_dir)
            .map_err(|e| format!("cannot clear stale {}: {e}", rollback_dir.display()))?;
    }
    fs::create_dir_all(&rollback_dir)
        .map_err(|e| format!("cannot create {}: {e}", rollback_dir.display()))?;
    let mut items = Vec::with_capacity(specs.len() + 1);
    for (file_name, executable) in specs
        .iter()
        .map(|s| (s.file_name.as_str(), true))
        .chain(std::iter::once((MANIFEST_FILE, false)))
    {
        let current = bin_dir.join(file_name);
        let existed = current.is_file();
        if existed {
            fs::copy(&current, rollback_dir.join(file_name)).map_err(|e| {
                format!("failed saving rollback copy of {}: {e}", current.display())
            })?;
        }
        items.push(RollbackItem {
            file_name: file_name.to_string(),
            existed,
            executable,
        });
    }
    Ok((rollback_dir, items))
}

fn abort_with_rollback(
    bin_dir: &Path,
    rollback_dir: &Path,
    items: &[RollbackItem],
    unit: Option<&str>,
    service: &mut dyn ServiceControl,
    cause: &str,
) -> Result {
    let mut restore_err: Option<String> = None;
    for item in items {
        let dst = bin_dir.join(&item.file_name);
        let step = if item.existed {
            install_file_atomic(&rollback_dir.join(&item.file_name), &dst, item.executable)
        } else if dst.exists() {
            fs::remove_file(&dst)
                .map_err(|e| format!("cannot remove newly installed {}: {e}", dst.display()))
        } else {
            Ok(())
        };
        if let Err(err) = step
            && restore_err.is_none()
        {
            restore_err = Some(err);
        }
    }
    if restore_err.is_none() {
        let _ = fs::remove_dir_all(rollback_dir);
    }
    let restart = unit.map(|u| service.start(u));
    let mut msg = format!("install failed ({cause}); ");
    match restore_err {
        None => msg.push_str("rolled back binaries safely"),
        Some(e) => {
            let _ = write!(msg, "rollback FAILED ({e})");
        }
    }
    if let Some(res) = restart {
        match res {
            Ok(()) => msg.push_str(" and restarted service"),
            Err(e) => {
                let _ = write!(msg, "; service restart after rollback failed ({e})");
            }
        }
    }
    Err(msg)
}

fn swap_and_verify(
    args: &InstallArgs,
    ctx: &InstallContext,
    service: &mut dyn ServiceControl,
    bin_dir: &Path,
    specs: &[BinarySpec],
    installed: &[InstalledBinary],
) -> Result {
    fs::create_dir_all(bin_dir)
        .map_err(|e| format!("cannot create --bin-dir {}: {e}", bin_dir.display()))?;
    let (rollback_dir, rollback_items) = stage_rollback(bin_dir, specs)?;
    for spec in specs {
        if let Err(err) = install_file_atomic(&spec.source, &spec.destination, true) {
            return abort_with_rollback(
                bin_dir,
                &rollback_dir,
                &rollback_items,
                args.service.as_deref(),
                service,
                &err,
            );
        }
    }
    if let Err(err) = write_install_manifest(bin_dir, ctx, args.profile, installed) {
        return abort_with_rollback(
            bin_dir,
            &rollback_dir,
            &rollback_items,
            args.service.as_deref(),
            service,
            &err,
        );
    }
    if let Some(unit) = args.service.as_deref() {
        let verify_err = match service.start(unit) {
            Err(e) => Some(e),
            Ok(()) => match service.is_active(unit) {
                Ok(true) => None,
                Ok(false) => Some(format!("service `{unit}` is not active after start")),
                Err(e) => Some(e),
            },
        };
        if let Some(err) = verify_err {
            let _ = service.stop(unit);
            return abort_with_rollback(
                bin_dir,
                &rollback_dir,
                &rollback_items,
                Some(unit),
                service,
                &err,
            );
        }
    }
    let _ = fs::remove_dir_all(&rollback_dir);
    Ok(())
}

fn verify_source_binaries(specs: &[BinarySpec]) -> Result<Vec<InstalledBinary>> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        if !spec.source.is_file() {
            return Err(format!(
                "expected built binary `{}` at {} (not found)",
                spec.name,
                spec.source.display()
            ));
        }
        let (size_bytes, fnv1a_64) = hash_file_fnv1a(&spec.source)?;
        out.push(InstalledBinary {
            name: spec.name.clone(),
            file_name: spec.file_name.clone(),
            source: spec.source.clone(),
            destination: spec.destination.clone(),
            size_bytes,
            fnv1a_64,
        });
    }
    Ok(out)
}

fn remove_paths(paths: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::with_capacity(paths.len());
    for path in paths {
        if path.exists() {
            fs::remove_file(path).map_err(|e| format!("cannot remove {}: {e}", path.display()))?;
            removed.push(path.clone());
        }
    }
    Ok(removed)
}

/// Execute `cargo xtask install` with an injectable [`ServiceControl`] and [`InstallContext`].
pub(crate) fn execute_install(
    args: &InstallArgs,
    ctx: &InstallContext,
    service: &mut dyn ServiceControl,
) -> Result<InstallReport> {
    let bin_dir = match &args.bin_dir {
        Some(dir) => dir.clone(),
        None => default_bin_dir_from(
            cfg!(windows),
            env::var_os("LOCALAPPDATA"),
            sace_host::home_dir(),
        )?,
    };
    let ws_target = ctx
        .target_dir
        .clone()
        .unwrap_or_else(|| ctx.repo_root.join("target"));
    let active_bins = discover_declared_bins(&ctx.repo_root)?;
    let (specs, built_commands) = build_specs(args, ctx, &bin_dir);
    let backup_plan = args
        .data_dir
        .as_deref()
        .map(|d| plan_data_backup(d, ctx.epoch_s, &ctx.git_sha))
        .transpose()?;
    let sessions_plan = if args.clean_sessions {
        plan_session_cleanup(&ctx.sace_home, args.origin.as_deref())?
    } else {
        Vec::new()
    };

    if args.dry_run {
        let installed = specs
            .into_iter()
            .map(|s| {
                let (size_bytes, fnv1a_64) =
                    hash_file_fnv1a(&s.source).unwrap_or_else(|_| (0, String::new()));
                InstalledBinary {
                    name: s.name,
                    file_name: s.file_name,
                    source: s.source,
                    destination: s.destination,
                    size_bytes,
                    fnv1a_64,
                }
            })
            .collect();
        return Ok(InstallReport {
            dry_run: true,
            profile: args.profile,
            git_sha: ctx.git_sha.clone(),
            target_orphans: find_target_orphans(&ws_target, &active_bins)?,
            bin_dir_leftovers: find_bin_dir_leftovers(&bin_dir)?,
            bin_dir,
            built_commands,
            installed,
            backup_dir: backup_plan.as_ref().map(|(d, _)| d.clone()),
            backed_up_files: backup_plan.map_or_else(Vec::new, |(_, f)| f),
            service: args.service.clone(),
            sessions_removed: sessions_plan,
        });
    }

    run_builds(args, ctx)?;
    let installed = verify_source_binaries(&specs)?;
    if let Some(unit) = args.service.as_deref() {
        service.stop(unit)?;
    }
    if let (Some(data_dir), Some((backup_dir, files))) = (&args.data_dir, &backup_plan)
        && let Err(err) = execute_data_backup(data_dir, backup_dir, files)
    {
        if let Some(unit) = args.service.as_deref() {
            let _ = service.start(unit);
        }
        return Err(format!(
            "pre-swap backup failed (refusing to swap binaries): {err}"
        ));
    }
    let pre_leftovers = find_bin_dir_leftovers(&bin_dir)?;
    swap_and_verify(args, ctx, service, &bin_dir, &specs, &installed)?;
    let mut cleaned_leftovers: BTreeSet<PathBuf> = pre_leftovers.into_iter().collect();
    for path in remove_paths(&find_bin_dir_leftovers(&bin_dir)?)? {
        cleaned_leftovers.insert(path);
    }
    Ok(InstallReport {
        dry_run: false,
        profile: args.profile,
        git_sha: ctx.git_sha.clone(),
        bin_dir,
        built_commands,
        installed,
        target_orphans: remove_paths(&find_target_orphans(&ws_target, &active_bins)?)?,
        bin_dir_leftovers: cleaned_leftovers.into_iter().collect(),
        backup_dir: backup_plan.as_ref().map(|(d, _)| d.clone()),
        backed_up_files: backup_plan.map_or_else(Vec::new, |(_, f)| f),
        service: args.service.clone(),
        sessions_removed: remove_paths(&sessions_plan)?,
    })
}

/// Format [`InstallReport`] as JSON.
/// Entrypoint for `cargo xtask install`.
pub(crate) fn install(flags: &[String]) -> Result {
    let args = parse_args(flags)?;
    if args.help {
        println!(
            "cargo xtask install [options]\n\n\
             Options:\n  \
               --bin-dir <dir>         Target dir (default: ~/.local/bin; Windows: %LOCALAPPDATA%\\sace\\bin or %USERPROFILE%\\.local\\bin)\n  \
               --profile <p>           Cargo profile: release (default) or debug\n  \
               --with-adapters         Also build adapters/rs and install sace-adapter-rs\n  \
               --service <unit>        Stop/start/verify systemd --user unit with auto-rollback\n  \
               --data-dir <dir>        Back up *.sace.db* and registry.json before swapping binaries\n  \
               --clean-sessions        Remove <SACE_HOME>/sgp-sessions/*.json after install\n  \
               --origin <url>          Scope --clean-sessions to sessions matching this origin URL\n  \
               --no-build              Skip running cargo build (install pre-built binaries)\n  \
               --dry-run               Print full plan without modifying disk or running commands\n  \
               --json                  Print summary as JSON\n  \
               -h, --help              Show this help"
        );
        return Ok(());
    }
    let root = repo_root();
    let sace_home = match env::var_os("SACE_HOME").filter(|v| !v.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => sace_host::home_dir()
            .ok_or_else(|| "cannot resolve SACE home; set SACE_HOME".to_string())?
            .join(".sace"),
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "xtask install timestamps backup directories and install manifests; not engine replay code"
    )]
    let epoch_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let git_sha = sace_host::program_command("git", None)
        .args(["rev-parse", "HEAD"])
        .current_dir(sace_host::plain_path(&root))
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let ctx = InstallContext {
        target_dir: env::var_os("CARGO_TARGET_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from),
        sace_home,
        epoch_s,
        git_sha,
        repo_root: root,
    };
    let report = execute_install(&args, &ctx, &mut SystemdUserService)?;
    if args.json {
        println!("{}", format_report_json(&report));
    } else {
        print!("{}", format_report_human(&report));
    }
    Ok(())
}
