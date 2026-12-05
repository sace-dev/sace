//! Workspace package targeting (#222 H3), Poetry/PDM/Hatch + `packageManager` detection (#222 H7),
//! and Yarn Berry `.yarn/` preservation helpers (#222 M10).

use super::{DepsAction, DepsError, DepsErrorCode, PackageManager};
use std::collections::{BTreeMap, BTreeSet};

const MAX_WORKSPACE_PACKAGE_LEN: usize = 256;

/// Validate an optional workspace `package` target (`--filter`, `-w`, `-p`, `--package`).
/// Rejects leading `-` (option injection), whitespace, shell metacharacters, and `..`.
pub(super) fn validate_workspace_package(pkg: &str) -> Result<(), DepsError> {
    let reject = |reason: &str| {
        Err(DepsError::new(
            DepsErrorCode::InvalidRequest,
            format!("invalid workspace `package` `{pkg}`: {reason}"),
        ))
    };
    if pkg.is_empty() || pkg.len() > MAX_WORKSPACE_PACKAGE_LEN {
        return reject("must be 1..=256 bytes");
    }
    if pkg.starts_with('-') {
        return reject("must not start with `-`");
    }
    if pkg.contains("..") || pkg.ends_with('/') || pkg.starts_with('/') {
        return reject("must not contain path traversal");
    }
    if !pkg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'/' | b'_' | b'-' | b'.'))
    {
        return reject("contains disallowed characters");
    }
    Ok(())
}

/// Validate and normalize an optional repo-relative subdirectory `dir` (`frontend`, `packages/web`).
pub(super) fn validate_workspace_dir(raw: &str) -> Result<String, DepsError> {
    crate::repo_config::normalize_rel_path(raw).map_err(|reason| {
        DepsError::new(
            DepsErrorCode::InvalidRequest,
            format!("invalid workspace `dir` `{raw}`: {reason}"),
        )
    })
}

/// Whether `path` is a Yarn Berry config / release / plugin / patch file under `.yarn/` or
/// `.yarnrc.yml` that must be projected into the dependency workspace (#222 M10).
#[must_use]
pub(super) fn is_yarn_berry_support_file(path: &str) -> bool {
    let trimmed = path.trim_start_matches('/');
    trimmed == ".yarnrc.yml"
        || trimmed.ends_with("/.yarnrc.yml")
        || has_yarn_support_segment(trimmed)
}

fn has_yarn_support_segment(path: &str) -> bool {
    let mut parts = path.split('/');
    while let Some(seg) = parts.next() {
        if seg == ".yarn" {
            return matches!(
                parts.next(),
                Some("releases" | "plugins" | "patches" | "sdks")
            );
        }
    }
    false
}

/// Parse the Corepack `"packageManager"` field from `package.json` (e.g. `"pnpm@9.1.0"`,
/// `"yarn@4.5.0+sha256..."`, `"bun@1.1.0"`, `"npm@10.8.0"`).
#[must_use]
pub(super) fn parse_package_manager_field(package_json: &str) -> Option<PackageManager> {
    let value: serde_json::Value = serde_json::from_str(package_json).ok()?;
    let raw = value.get("packageManager")?.as_str()?.trim();
    let name = raw.split('@').next().unwrap_or(raw).trim();
    match name {
        "pnpm" => Some(PackageManager::Pnpm),
        "yarn" => Some(PackageManager::Yarn),
        "bun" => Some(PackageManager::Bun),
        "npm" => Some(PackageManager::Npm),
        _ => None,
    }
}

/// Detect Poetry, PDM, or Hatch from a `pyproject.toml`'s `[tool.*]` table headers (#222 H7).
/// Returns `None` when `[tool.uv]` is present without Poetry/PDM so `uv` keeps precedence.
#[must_use]
pub(super) fn detect_pyproject_manager(pyproject_toml: &str) -> Option<PackageManager> {
    let mut has_poetry = false;
    let mut has_pdm = false;
    let mut has_hatch = false;
    let mut has_uv = false;
    for raw_line in pyproject_toml.lines() {
        let line = raw_line.trim();
        if !line.starts_with('[') {
            continue;
        }
        let header = line
            .trim_start_matches('[')
            .split(']')
            .next()
            .unwrap_or("")
            .trim();
        if header == "tool.poetry" || header.starts_with("tool.poetry.") {
            has_poetry = true;
        } else if header == "tool.pdm" || header.starts_with("tool.pdm.") {
            has_pdm = true;
        } else if header == "tool.hatch" || header.starts_with("tool.hatch.") {
            has_hatch = true;
        } else if header == "tool.uv" || header.starts_with("tool.uv.") {
            has_uv = true;
        }
    }
    if has_poetry {
        Some(PackageManager::Poetry)
    } else if has_pdm {
        Some(PackageManager::Pdm)
    } else if has_hatch && !has_uv {
        Some(PackageManager::Hatch)
    } else {
        None
    }
}

/// Detect a manager from filenames within ONE directory (optional manifest contents for
/// `package.json` `packageManager` and `pyproject.toml` `[tool.*]`).
fn detect_single_dir(
    names: &BTreeSet<&str>,
    package_json: Option<&str>,
    pyproject_toml: Option<&str>,
    uv_available: bool,
) -> Option<PackageManager> {
    let has = |name: &str| names.contains(name);
    if has("pnpm-lock.yaml") {
        Some(PackageManager::Pnpm)
    } else if has("yarn.lock") {
        Some(PackageManager::Yarn)
    } else if has("bun.lock") || has("bun.lockb") {
        Some(PackageManager::Bun)
    } else if has("package-lock.json") || has("npm-shrinkwrap.json") {
        Some(PackageManager::Npm)
    } else if has("package.json") {
        package_json
            .and_then(parse_package_manager_field)
            .or(Some(PackageManager::Npm))
    } else if has("Cargo.toml") {
        Some(PackageManager::Cargo)
    } else if has("uv.lock") {
        Some(PackageManager::Uv)
    } else if has("poetry.lock") {
        Some(PackageManager::Poetry)
    } else if has("pdm.lock") {
        Some(PackageManager::Pdm)
    } else if has("pyproject.toml") {
        if let Some(mgr) = pyproject_toml.and_then(detect_pyproject_manager) {
            Some(mgr)
        } else if uv_available {
            Some(PackageManager::Uv)
        } else {
            Some(PackageManager::Pip)
        }
    } else if has("requirements.txt") {
        Some(PackageManager::Pip)
    } else {
        None
    }
}

/// Lockfile-only detection in one directory (used so a root workspace lockfile like
/// `pnpm-lock.yaml` wins over a subpackage's bare `package.json` when targeting `dir`).
fn detect_lockfile_only(names: &BTreeSet<&str>) -> Option<PackageManager> {
    let has = |name: &str| names.contains(name);
    if has("pnpm-lock.yaml") {
        Some(PackageManager::Pnpm)
    } else if has("yarn.lock") {
        Some(PackageManager::Yarn)
    } else if has("bun.lock") || has("bun.lockb") {
        Some(PackageManager::Bun)
    } else if has("package-lock.json") || has("npm-shrinkwrap.json") {
        Some(PackageManager::Npm)
    } else if has("Cargo.lock") {
        Some(PackageManager::Cargo)
    } else if has("uv.lock") {
        Some(PackageManager::Uv)
    } else if has("poetry.lock") {
        Some(PackageManager::Poetry)
    } else if has("pdm.lock") {
        Some(PackageManager::Pdm)
    } else {
        None
    }
}

/// Path-only detection (used by [`super::detect_package_manager`]): checks root first, then falls
/// back to subdirectory manifests when every manifest-holding subdir agrees on ONE manager (#222 H3).
pub(super) fn detect_in_paths(
    paths: &[&str],
    uv_available: bool,
) -> Result<PackageManager, DepsError> {
    let mut by_dir: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for path in paths {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", *path));
        by_dir.entry(dir).or_default().insert(name);
    }
    if let Some(root) = by_dir.get("")
        && let Some(mgr) = detect_single_dir(root, None, None, uv_available)
    {
        return Ok(mgr);
    }
    let mut sub_managers = BTreeSet::new();
    for (dir, names) in &by_dir {
        if dir.is_empty() {
            continue;
        }
        if let Some(mgr) = detect_single_dir(names, None, None, uv_available) {
            sub_managers.insert(mgr.as_str());
        }
    }
    if sub_managers.len() == 1
        && let Some(only) = sub_managers.iter().next()
        && let Some(mgr) = PackageManager::ALL.iter().find(|m| m.as_str() == *only)
    {
        return Ok(*mgr);
    }
    if sub_managers.len() > 1 {
        return Err(DepsError::new(
            DepsErrorCode::NoManifest,
            "multiple ecosystems found in subdirectories; pass `dir` or `manager` explicitly",
        ));
    }
    Err(DepsError::new(
        DepsErrorCode::NoManifest,
        "no supported manifest found (package.json, Cargo.toml, pyproject.toml, \
         requirements.txt or a lockfile); pass `manager` explicitly",
    ))
}

/// Content-aware package manager detection using projected manifest texts and optional `dir`
/// targeting (#222 H3 + H7).
pub(super) fn detect_package_manager_with_manifests(
    files: &BTreeMap<String, String>,
    dir: Option<&str>,
    uv_available: bool,
) -> Result<PackageManager, DepsError> {
    let mut by_dir: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for path in files.keys() {
        let (d, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
        by_dir.entry(d).or_default().insert(name);
    }
    let text_in = |d: &str, name: &str| -> Option<&str> {
        let key = if d.is_empty() {
            name.to_owned()
        } else {
            format!("{d}/{name}")
        };
        files.get(&key).map(String::as_str)
    };
    let root_names = by_dir.get("");
    if let Some(target_dir) = dir {
        let sub = by_dir.get(target_dir);
        // 1. Subdir's own lockfile wins if present.
        if let Some(names) = sub
            && let Some(mgr) = detect_lockfile_only(names)
        {
            return Ok(mgr);
        }
        // 2. Workspace root lockfile / packageManager (e.g. root pnpm-lock.yaml for packages/web).
        if let Some(names) = sub
            && names.contains("package.json")
            && let Some(root) = root_names
        {
            if let Some(mgr) = detect_lockfile_only(root).filter(|m| {
                matches!(
                    m,
                    PackageManager::Pnpm
                        | PackageManager::Yarn
                        | PackageManager::Bun
                        | PackageManager::Npm
                )
            }) {
                return Ok(mgr);
            }
            if let Some(mgr) = text_in("", "package.json").and_then(parse_package_manager_field) {
                return Ok(mgr);
            }
        }
        // 3. Subdir's own manifest + content inspection.
        if let Some(names) = sub
            && let Some(mgr) = detect_single_dir(
                names,
                text_in(target_dir, "package.json"),
                text_in(target_dir, "pyproject.toml"),
                uv_available,
            )
        {
            return Ok(mgr);
        }
        return Err(DepsError::new(
            DepsErrorCode::NoManifest,
            format!("no supported manifest in `{target_dir}`; pass `manager` explicitly"),
        ));
    }
    // Root check first (with manifest contents).
    if let Some(root) = root_names
        && let Some(mgr) = detect_single_dir(
            root,
            text_in("", "package.json"),
            text_in("", "pyproject.toml"),
            uv_available,
        )
    {
        return Ok(mgr);
    }
    // Subdirectory fallback when root has no manifest.
    let mut sub_managers = BTreeSet::new();
    for (d, names) in &by_dir {
        if d.is_empty() {
            continue;
        }
        if let Some(mgr) = detect_single_dir(
            names,
            text_in(d, "package.json"),
            text_in(d, "pyproject.toml"),
            uv_available,
        ) {
            sub_managers.insert(mgr.as_str());
        }
    }
    if sub_managers.len() == 1
        && let Some(only) = sub_managers.iter().next()
        && let Some(mgr) = PackageManager::ALL.iter().find(|m| m.as_str() == *only)
    {
        return Ok(*mgr);
    }
    if sub_managers.len() > 1 {
        return Err(DepsError::new(
            DepsErrorCode::NoManifest,
            "multiple ecosystems found in subdirectories; pass `dir` or `manager` explicitly",
        ));
    }
    Err(DepsError::new(
        DepsErrorCode::NoManifest,
        "no supported manifest found (package.json, Cargo.toml, pyproject.toml, \
         requirements.txt or a lockfile); pass `manager` explicitly",
    ))
}

/// Apply workspace targeting flags (`-w`, `--filter`, `-p`, `--package`, `workspace`) onto `args`
/// (#222 H3).
pub(super) fn apply_workspace_targeting(
    manager: PackageManager,
    action: DepsAction,
    package: Option<&str>,
    pnpm_workspace_root: bool,
    args: &mut Vec<String>,
) -> Result<(), DepsError> {
    if let Some(pkg) = package {
        match manager {
            PackageManager::Pnpm | PackageManager::Bun => {
                args.insert(0, pkg.to_owned());
                args.insert(0, "--filter".to_owned());
            }
            PackageManager::Npm => {
                // Insert `-w <pkg>` right after `install` / `uninstall`.
                let pos = usize::from(!args.is_empty());
                args.insert(pos, pkg.to_owned());
                args.insert(pos, "-w".to_owned());
            }
            PackageManager::Yarn => {
                if matches!(action, DepsAction::Add | DepsAction::Remove) {
                    args.insert(0, pkg.to_owned());
                    args.insert(0, "workspace".to_owned());
                }
            }
            PackageManager::Cargo => {
                if matches!(action, DepsAction::Add | DepsAction::Remove) {
                    let pos = usize::from(!args.is_empty());
                    args.insert(pos, pkg.to_owned());
                    args.insert(pos, "-p".to_owned());
                }
            }
            PackageManager::Uv => {
                let pos = usize::from(!args.is_empty());
                args.insert(pos, pkg.to_owned());
                args.insert(pos, "--package".to_owned());
            }
            PackageManager::Poetry
            | PackageManager::Pdm
            | PackageManager::Hatch
            | PackageManager::Pip => {
                return Err(DepsError::new(
                    DepsErrorCode::InvalidRequest,
                    format!(
                        "`{manager}` does not support workspace `package` targeting; use `dir` instead"
                    ),
                ));
            }
        }
    } else if manager == PackageManager::Pnpm
        && pnpm_workspace_root
        && matches!(action, DepsAction::Add | DepsAction::Remove)
    {
        // pnpm refuses `pnpm add` / `pnpm remove` at a workspace root without `-w`.
        let pos = usize::from(!args.is_empty());
        args.insert(pos, "-w".to_owned());
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit test suite")]
mod tests {
    use super::super::{
        DepsAction, DepsErrorCode, InstallPackagesRequest, PackageManager,
        build_manager_command_for_request,
    };
    use super::{
        detect_package_manager_with_manifests, detect_pyproject_manager,
        is_yarn_berry_support_file, parse_package_manager_field, validate_workspace_dir,
        validate_workspace_package,
    };
    use std::collections::BTreeMap;

    #[test]
    fn h3_workspace_targeting_flags_for_pnpm_npm_cargo_uv_yarn() {
        let req = |pkg: Option<&str>, action: DepsAction| InstallPackagesRequest {
            action,
            packages: if action == DepsAction::Sync {
                Vec::new()
            } else {
                vec!["lodash".to_owned()]
            },
            package: pkg.map(str::to_owned),
            ..InstallPackagesRequest::default()
        };

        // pnpm workspace root without package -> -w
        let (_, args) = build_manager_command_for_request(
            PackageManager::Pnpm,
            &req(None, DepsAction::Add),
            true,
        )
        .unwrap();
        assert_eq!(args, ["add", "-w", "--ignore-scripts", "lodash"]);

        // pnpm with package -> --filter <pkg>
        let (_, args) = build_manager_command_for_request(
            PackageManager::Pnpm,
            &req(Some("@org/web"), DepsAction::Add),
            true,
        )
        .unwrap();
        assert_eq!(
            args,
            ["--filter", "@org/web", "add", "--ignore-scripts", "lodash"]
        );

        // npm with package -> -w <pkg>
        let (_, args) = build_manager_command_for_request(
            PackageManager::Npm,
            &req(Some("@org/web"), DepsAction::Add),
            false,
        )
        .unwrap();
        assert_eq!(
            args,
            [
                "install",
                "-w",
                "@org/web",
                "--no-audit",
                "--no-fund",
                "--ignore-scripts",
                "lodash"
            ]
        );

        // cargo with package -> -p <pkg>
        let (_, args) = build_manager_command_for_request(
            PackageManager::Cargo,
            &req(Some("my-crate"), DepsAction::Add),
            false,
        )
        .unwrap();
        assert_eq!(args, ["add", "-p", "my-crate", "lodash"]);

        // uv with package -> --package <pkg>
        let (_, args) = build_manager_command_for_request(
            PackageManager::Uv,
            &req(Some("my-pkg"), DepsAction::Add),
            false,
        )
        .unwrap();
        assert_eq!(args, ["add", "--package", "my-pkg", "lodash"]);

        // yarn with package -> yarn workspace <pkg> add ...
        let (_, args) = build_manager_command_for_request(
            PackageManager::Yarn,
            &req(Some("web"), DepsAction::Add),
            false,
        )
        .unwrap();
        assert_eq!(args, ["workspace", "web", "add", "lodash"]);
    }

    #[test]
    fn h3_validation_rejects_option_injection_and_traversal() {
        assert!(validate_workspace_package("@org/web").is_ok());
        assert!(validate_workspace_package("my-crate_1.0").is_ok());
        assert_eq!(
            validate_workspace_package("--evil").unwrap_err().code,
            DepsErrorCode::InvalidRequest
        );
        assert_eq!(
            validate_workspace_package("../escape").unwrap_err().code,
            DepsErrorCode::InvalidRequest
        );
        assert_eq!(
            validate_workspace_dir("../outside").unwrap_err().code,
            DepsErrorCode::InvalidRequest
        );
        assert_eq!(
            validate_workspace_dir("packages/web").unwrap(),
            "packages/web"
        );
    }

    #[test]
    fn h7_detects_poetry_pdm_hatch_and_package_manager_field() {
        assert_eq!(
            parse_package_manager_field(r#"{"packageManager":"pnpm@9.1.0"}"#),
            Some(PackageManager::Pnpm)
        );
        assert_eq!(
            parse_package_manager_field(r#"{"packageManager":"yarn@4.5.0+sha256.abc"}"#),
            Some(PackageManager::Yarn)
        );
        assert_eq!(
            parse_package_manager_field(r#"{"packageManager":"bun@1.1.0"}"#),
            Some(PackageManager::Bun)
        );
        assert_eq!(
            detect_pyproject_manager("[tool.poetry]\nname = \"app\"\n"),
            Some(PackageManager::Poetry)
        );
        assert_eq!(
            detect_pyproject_manager("[tool.pdm.dev-dependencies]\n"),
            Some(PackageManager::Pdm)
        );
        assert_eq!(
            detect_pyproject_manager("[tool.hatch.envs.default]\n"),
            Some(PackageManager::Hatch)
        );
        assert_eq!(
            detect_pyproject_manager("[tool.hatch.build]\n[tool.uv]\n"),
            None
        );

        let files = BTreeMap::from([(
            "package.json".to_owned(),
            r#"{"name":"app","packageManager":"yarn@4.3.0"}"#.to_owned(),
        )]);
        assert_eq!(
            detect_package_manager_with_manifests(&files, None, true).unwrap(),
            PackageManager::Yarn
        );

        // Subdir targeting inherits workspace root pnpm-lock.yaml
        let mono = BTreeMap::from([
            (
                "pnpm-lock.yaml".to_owned(),
                "lockfileVersion: '9.0'\n".to_owned(),
            ),
            ("package.json".to_owned(), r#"{"private":true}"#.to_owned()),
            (
                "packages/web/package.json".to_owned(),
                r#"{"name":"web"}"#.to_owned(),
            ),
        ]);
        assert_eq!(
            detect_package_manager_with_manifests(&mono, Some("packages/web"), true).unwrap(),
            PackageManager::Pnpm
        );

        // Polyglot subdir detection requires `dir` when ambiguous, succeeds when targeted
        let poly = BTreeMap::from([
            (
                "frontend/package.json".to_owned(),
                r#"{"packageManager":"bun@1.1.0"}"#.to_owned(),
            ),
            (
                "backend/pyproject.toml".to_owned(),
                "[tool.poetry]\nname = \"api\"\n".to_owned(),
            ),
        ]);
        assert_eq!(
            detect_package_manager_with_manifests(&poly, None, true)
                .unwrap_err()
                .code,
            DepsErrorCode::NoManifest
        );
        assert_eq!(
            detect_package_manager_with_manifests(&poly, Some("frontend"), true).unwrap(),
            PackageManager::Bun
        );
        assert_eq!(
            detect_package_manager_with_manifests(&poly, Some("backend"), true).unwrap(),
            PackageManager::Poetry
        );
    }

    #[test]
    fn m10_yarn_berry_support_files_are_preserved() {
        assert!(is_yarn_berry_support_file(".yarnrc.yml"));
        assert!(is_yarn_berry_support_file(".yarn/releases/yarn-4.5.0.cjs"));
        assert!(is_yarn_berry_support_file(
            ".yarn/plugins/@yarnpkg/plugin-workspace-tools.cjs"
        ));
        assert!(is_yarn_berry_support_file("packages/app/.yarnrc.yml"));
        assert!(!is_yarn_berry_support_file(
            ".yarn/cache/lodash-npm-4.17.21.zip"
        ));
    }
}
