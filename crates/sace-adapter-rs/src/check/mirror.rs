use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::import;
use crate::model::sha256_hex;
use crate::project::Projection;
use crate::resolve::normalize_rel;

use super::advance_mtime_past;
use super::cargo_env::metadata;
use super::engines::{join_prefix, manifest_cache_key};
use super::manifest::{PackageScope, sync_ancestor_config, synthesize_manifest};
use super::state::{CheckState, MetaCache};

/// Filesystem walk of `root` (no git): skips `.git`, `node_modules`, dot-dirs other than `.cargo`,
/// and `target/` directories that are Cargo build output — but NOT a source module directory that
/// happens to be named `target` (`src/input/target/mod.rs`).
pub(super) fn walk_tree(root: &Path, out: &mut Vec<String>) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            let Ok(ft) = ent.file_type() else { continue };
            let p = ent.path();
            if ft.is_dir() {
                if name == "node_modules"
                    || name == ".git"
                    || (name.starts_with('.') && name != ".cargo")
                    || (name == "target" && import::is_build_output_dir(&p))
                {
                    continue;
                }
                stack.push(p);
            } else if ft.is_file()
                && let Ok(rel) = p.strip_prefix(root)
            {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    out.sort();
}

/// The base files of `dir` to mirror. Inside a git worktree: every tracked file (git already
/// applied `.gitignore`, including `!…/target/…` re-includes; deleted files are skipped and
/// submodules walked), every untracked-but-not-ignored file outside build / vendor dirs, plus
/// the Cargo inputs that are often ignored (`Cargo.lock`, `rust-toolchain*`, `.cargo/**`), plus
/// small gitignored build inputs ([`ignored_base_files`]). Otherwise a filesystem walk
/// ([`walk_tree`]).
pub(super) fn mirror_base_files(dir: &Path) -> Vec<String> {
    let Some(git) = import::git_files(dir) else {
        let mut out = Vec::new();
        walk_tree(dir, &mut out);
        return out;
    };
    let mut out: BTreeSet<String> = BTreeSet::new();
    for rel in &git.tracked {
        match fs::symlink_metadata(dir.join(rel)) {
            Ok(m) if m.is_file() => {
                out.insert(rel.clone());
            }
            Ok(m) if m.is_dir() => {
                let mut sub = Vec::new();
                walk_tree(&dir.join(rel), &mut sub);
                out.extend(sub.into_iter().map(|r| format!("{rel}/{r}")));
            }
            _ => {}
        }
    }
    for rel in &git.untracked {
        if !import::untracked_in_skipped_dir(dir, rel)
            && fs::symlink_metadata(dir.join(rel)).is_ok_and(|m| m.is_file())
        {
            out.insert(rel.clone());
        }
    }
    for f in ["Cargo.lock", "rust-toolchain", "rust-toolchain.toml"] {
        if dir.join(f).is_file() {
            out.insert(f.to_string());
        }
    }
    out.extend(ignored_base_files(dir));
    let mut cargo_cfg = Vec::new();
    walk_tree(&dir.join(".cargo"), &mut cargo_cfg);
    out.extend(cargo_cfg.into_iter().map(|r| format!(".cargo/{r}")));
    out.into_iter().collect()
}

/// Write `bytes` to `path` only when they differ, so an unchanged mirror file keeps its mtime
/// (and cargo its warm fingerprint); a changed one always advances its mtime past its previous
/// one and its mirror's `watermark` ([`CheckState::mirror_mtime_floor`]; #284, #296).
pub(super) fn write_if_changed(
    path: &Path,
    bytes: &[u8],
    watermark: SystemTime,
) -> Result<bool, String> {
    if fs::read(path).ok().as_deref() == Some(bytes) {
        return Ok(false);
    }
    let previous = fs::metadata(path).and_then(|meta| meta.modified()).ok();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    fs::write(path, bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
    advance_mtime_past(path, previous, watermark);
    Ok(true)
}

/// Copy one base file into the mirror: bytes only when they differ (cargo fingerprints stay
/// warm), and ALWAYS the permission bits, so an executable (a repo-local `linker = "scripts/…"`
/// wrapper, a build helper) stays executable — including a stale `0644` copy left in a
/// persistent scratch dir by an older adapter whose bytes already match. `watermark` is the
/// mirror's ([`write_if_changed`]).
pub(super) fn mirror_file(src: &Path, dst: &Path, watermark: SystemTime) -> Result<bool, String> {
    let bytes = fs::read(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    let changed = write_if_changed(dst, &bytes, watermark)?;
    sync_permissions(src, dst)?;
    Ok(changed)
}

#[cfg(unix)]
pub(super) fn sync_permissions(src: &Path, dst: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| {
        fs::metadata(p)
            .map(|m| m.permissions().mode() & 0o7777)
            .map_err(|e| format!("stat {}: {e}", p.display()))
    };
    // Owner-writable always: the mirror rewrites overlay files in place.
    let want = mode(src)? | 0o200;
    if mode(dst)? != want {
        fs::set_permissions(dst, fs::Permissions::from_mode(want))
            .map_err(|e| format!("chmod {}: {e}", dst.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn sync_permissions(_src: &Path, _dst: &Path) -> Result<(), String> {
    Ok(())
}

pub(super) fn configured_dir(explicit: Option<&Path>, var: &str, default_leaf: &str) -> PathBuf {
    let dir = explicit.map_or_else(
        || {
            std::env::var(var).map_or_else(
                |_| {
                    std::env::temp_dir()
                        .join("sace-adapter-rs")
                        .join(default_leaf)
                },
                PathBuf::from,
            )
        },
        Path::to_path_buf,
    );
    // Cargo runs with the mirror as its cwd. Resolve relative overrides in the adapter so
    // Cargo and the target lock use the same directory.
    std::path::absolute(&dir).unwrap_or(dir)
}

pub(super) struct Mirror {
    pub(super) scratch: PathBuf,
    pub(super) paths: PathMap,
    pub(super) workspace_mode: bool,
    /// `-p` selection of a workspace-mode check (`None`: `--workspace`), see
    /// [`PackageScope::for_check`].
    pub(super) scope: Option<PackageScope>,
    /// Repo-layout root when a nested workspace reaches path packages outside itself (#92): the
    /// mirror is then `<layout>/<sub_prefix>` and those packages sit at their repo-relative
    /// paths under `layout`, so `../../crates/x` resolves inside the scratch dir.
    pub(super) layout: Option<PathBuf>,
    /// Repo-relative dirs of the external path packages mirrored under `layout`.
    pub(super) external: BTreeSet<String>,
}

impl Mirror {
    /// Whether the snapshot path lies in an external path package mirrored beside a nested
    /// workspace ([`Mirror::layout`]).
    pub(super) fn is_external(&self, path_meta: &str) -> bool {
        let workspace_path = self.paths.to_mirror(path_meta).is_some();
        self.external.iter().any(|directory| {
            if directory.is_empty() {
                return !workspace_path;
            }
            let ancestor = self
                .paths
                .sub_prefix
                .strip_prefix(directory)
                .is_some_and(|tail| tail.starts_with('/'));
            (!workspace_path || !ancestor)
                && path_meta
                    .strip_prefix(directory)
                    .is_some_and(|tail| tail.starts_with('/'))
        })
    }

    /// The directory this mirror's files are written under: the repo-layout root when there is
    /// one, else the scratch dir itself. Its mtime watermark is keyed by it (#296).
    pub(super) fn root(&self) -> &Path {
        self.layout.as_deref().unwrap_or(&self.scratch)
    }

    /// Whether the snapshot changes a file of an external path package relative to `root` on
    /// disk (a projection whose text differs, or a whole-file delete).
    pub(super) fn external_edited(
        &self,
        root: &Path,
        projections: &BTreeMap<String, Projection>,
        deleted: &BTreeSet<String>,
    ) -> bool {
        deleted.iter().any(|p| self.is_external(p))
            || projections.iter().any(|(p, pr)| {
                self.is_external(p)
                    && fs::read_to_string(root.join(p)).ok().as_deref() != Some(pr.text.as_str())
            })
    }

    /// The directory every local source of the check lives under: the repo layout of a nested
    /// workspace with external path packages, else the mirror itself.
    pub(super) fn local_root(&self) -> &Path {
        self.layout.as_deref().unwrap_or(&self.scratch)
    }

    /// Snapshot path of a file rustc reported (relative to the mirror, or absolute; a file of an
    /// external path package maps to its repo-relative path).
    pub(super) fn snapshot_path(&self, file: &str) -> String {
        let file = compiler_path(file);
        if !compiler_path_is_absolute(&file) {
            return normalize_rel(&self.paths.to_snapshot(&file));
        }
        if let Some(layout) = &self.layout
            && let Some(rel) = compiler_relative_to(&file, layout)
        {
            return rel.to_owned();
        }
        self.paths
            .to_snapshot(compiler_relative_to(&file, &self.scratch).unwrap_or(&file))
    }
}

/// Maps snapshot paths (`path_meta`, relative to the import `root`) to paths inside the mirror
/// (relative to `manifest_dir`) and back. Either side may contain the other: an import of a
/// member crate (`root` below `manifest_dir`, `root_prefix = "crates/a"`) or a nested standalone
/// workspace below the import root (`manifest_dir` below `root`, `sub_prefix = "tools/x"`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PathMap {
    /// `root` relative to `manifest_dir` (`""` unless `root` is below it).
    pub(super) root_prefix: String,
    /// `manifest_dir` relative to `root` (`""` unless `manifest_dir` is below it).
    pub(super) sub_prefix: String,
}

impl PathMap {
    pub(super) fn new(root: &Path, manifest_dir: &Path) -> Self {
        let rel = |a: &Path, b: &Path| {
            a.strip_prefix(b)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default()
        };
        PathMap {
            root_prefix: rel(root, manifest_dir),
            sub_prefix: rel(manifest_dir, root),
        }
    }

    /// Mirror path of a snapshot file, or `None` when the file is outside `manifest_dir`.
    pub(super) fn to_mirror(&self, path_meta: &str) -> Option<String> {
        let path_meta = compiler_path(path_meta);
        if self.sub_prefix.is_empty() {
            Some(join_prefix(&self.root_prefix, &path_meta))
        } else {
            path_meta
                .strip_prefix(&format!("{}/", self.sub_prefix))
                .map(String::from)
        }
    }

    /// Snapshot path of a mirror-relative file (absolute paths are returned unchanged).
    pub(super) fn to_snapshot(&self, rel: &str) -> String {
        let rel = compiler_path(rel);
        if compiler_path_is_absolute(&rel) {
            return rel;
        }
        if !self.sub_prefix.is_empty() {
            return join_prefix(&self.sub_prefix, &rel);
        }
        rel.strip_prefix(&format!("{}/", self.root_prefix))
            .map_or(rel.clone(), String::from)
    }
}

/// Mirror the requested workspace and overlay its snapshot, retaining the import's directory
/// layout for nested workspaces. Cargo can then resolve sibling path dependencies and local
/// patch sources, including transitive packages whose own manifests inherit from another root.
pub(super) fn sync_mirror(
    state: &mut CheckState,
    root: &Path,
    manifest_dir: &Path,
    projections: &BTreeMap<String, Projection>,
    deleted: &BTreeSet<String>,
    leaf: &str,
) -> Result<Mirror, String> {
    let meta = metadata(&mut state.meta, manifest_dir)?;
    let ws_root = PathBuf::from(meta["workspace_root"].as_str().unwrap_or(""));
    let ws_root = sace_host::canonical_plain(&ws_root).unwrap_or(ws_root);
    let workspace_mode = ws_root == manifest_dir;
    let paths = PathMap::new(root, manifest_dir);
    if state.snapshot_mirrors.contains_key(root) {
        let mut external = if paths.sub_prefix.is_empty() {
            BTreeSet::new()
        } else {
            external_path_packages(state, root, manifest_dir, &meta)?
        };
        if let Some(files) = state.snapshot_mirrors.peek(root) {
            external.extend(possible_dependency_packages(
                root,
                root,
                manifest_dir,
                &meta,
                files
                    .overlays
                    .iter()
                    .filter(|(_, hash)| hash.is_some())
                    .map(|(path, _)| path.as_str()),
            ));
        }
        return Ok(Mirror {
            scratch: manifest_dir.to_path_buf(),
            paths,
            workspace_mode,
            scope: None,
            layout: Some(root.to_path_buf()),
            external,
        });
    }
    let nested_workspace = workspace_mode && !paths.sub_prefix.is_empty();
    let mut external = if nested_workspace {
        external_path_packages(state, root, manifest_dir, &meta)?
    } else {
        BTreeSet::new()
    };
    let manifest_text = if workspace_mode {
        fs::read_to_string(manifest_dir.join("Cargo.toml"))
            .map_err(|e| format!("read Cargo.toml: {e}"))?
    } else {
        let want = manifest_dir.join("Cargo.toml");
        let pkg = meta["packages"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|p| {
                p["manifest_path"].as_str().map(|m| {
                    sace_host::canonical_plain(Path::new(m)).unwrap_or_else(|_| PathBuf::from(m))
                }) == Some(want.clone())
            })
            .ok_or_else(|| format!("package for {} not found in cargo metadata", want.display()))?;
        synthesize_manifest(pkg, manifest_dir, &ws_root)
    };
    // Cargo's no-deps metadata omits patch sources, which can also live outside the workspace.
    let repo_layout = nested_workspace
        && (!external.is_empty()
            || manifest_text.lines().any(|line| {
                line.trim_start().strip_prefix('[').is_some_and(|table| {
                    ["patch", "\"patch\"", "'patch'"].iter().any(|key| {
                        table
                            .trim_start()
                            .strip_prefix(key)
                            .is_some_and(|rest| rest.trim_start().starts_with(['.', ']']))
                    })
                })
            }));
    let key = manifest_cache_key(manifest_dir);
    let explicit_scratch = state.explicit_scratch();
    let scratch_parent = if explicit_scratch {
        state.scratch_root().join(&key)
    } else {
        // Concurrent adapter processes must use isolated projected sources.
        state
            .scratch_root()
            .join(format!("{key}-p{}", std::process::id()))
    };
    let layout = repo_layout.then(|| {
        let root_key = manifest_cache_key(root);
        scratch_parent.join(format!("{leaf}-repo-{root_key}"))
    });
    let scratch = match &layout {
        Some(layout) => layout.join(&paths.sub_prefix),
        None => scratch_parent.join(leaf),
    };
    fs::create_dir_all(&scratch).map_err(|e| format!("mkdir {}: {e}", scratch.display()))?;
    let scratch_parent = sace_host::canonical_plain(&scratch_parent).unwrap_or(scratch_parent);
    if !explicit_scratch {
        state.owned_scratches.insert(scratch_parent.clone());
    }
    let scratch = sace_host::canonical_plain(&scratch).unwrap_or(scratch);
    let layout = layout.map(|layout| sace_host::canonical_plain(&layout).unwrap_or(layout));
    let mirror_root = layout.as_deref().unwrap_or(&scratch);
    let watermark = state.mirror_mtime_floor(mirror_root);
    let source = if repo_layout { root } else { manifest_dir };
    // A repo-layout mirror already contains the workspace's ancestor Cargo config.
    sync_ancestor_config(&scratch_parent, root, source, watermark)?;
    let source_paths = PathMap::new(root, source);

    let mut overlay: BTreeMap<String, Vec<u8>> = projections
        .iter()
        .filter_map(|(path, projection)| {
            let relative = source_paths.to_mirror(path)?;
            Some((relative, projection.text.clone().into_bytes()))
        })
        .collect();
    let gone: BTreeSet<String> = deleted
        .iter()
        .filter_map(|path| source_paths.to_mirror(path))
        .filter(|path| !overlay.contains_key(path))
        .collect();
    let manifest_rel = if repo_layout {
        join_prefix(&paths.sub_prefix, "Cargo.toml")
    } else {
        "Cargo.toml".to_string()
    };
    overlay.insert(manifest_rel, manifest_text.into_bytes());
    if !workspace_mode && let Ok(lock) = fs::read(ws_root.join("Cargo.lock")) {
        overlay.insert("Cargo.lock".into(), lock);
    }

    sync_base_tree(state, source, manifest_dir, mirror_root, &overlay, &gone)?;
    if let Some(manifests) = state.mirrored_manifests.peek(mirror_root) {
        external.extend(possible_dependency_packages(
            root,
            source,
            manifest_dir,
            &meta,
            manifests.iter().map(String::as_str),
        ));
    }
    for (rel, bytes) in &overlay {
        if rel == "Cargo.lock" && !workspace_mode {
            let src = sha256_hex(bytes);
            let dst = mirror_root.join(rel);
            if state.lock_source.peek(&scratch) == Some(&src) && dst.is_file() {
                continue;
            }
            write_if_changed(&dst, bytes, watermark)?;
            state.lock_source.insert(scratch.clone(), src);
            continue;
        }
        write_if_changed(&mirror_root.join(rel), bytes, watermark)?;
    }
    for rel in &gone {
        let _ = fs::remove_file(mirror_root.join(rel));
    }
    state.last_overlay.insert(
        mirror_root.to_path_buf(),
        overlay.keys().chain(&gone).cloned().collect(),
    );
    Ok(Mirror {
        scratch,
        paths,
        workspace_mode,
        scope: None,
        layout,
        external,
    })
}

/// Repo-relative dirs of every local (`path`) package the nested workspace at `manifest_dir`
/// reaches outside itself, transitively (#92). A workspace mirror copies its manifests verbatim,
/// so a relative path such as `../../../../crates/x` must find `crates/x` at the same relative
/// spot inside the scratch dir. The closure walks `cargo metadata --no-deps` of each package
/// (one call answers its whole workspace). A relative dependency that climbs above the import
/// root cannot be mirrored. An absolute dependency outside the repo is read in place.
pub(super) fn external_path_packages(
    state: &mut CheckState,
    root: &Path,
    manifest_dir: &Path,
    meta: &Value,
) -> Result<BTreeSet<String>, String> {
    let canon = |p: &Path| sace_host::canonical_plain(p).unwrap_or_else(|_| p.to_path_buf());
    let root = canon(root);
    let manifest_dir = canon(manifest_dir);
    let mut index: BTreeMap<PathBuf, (PathBuf, Vec<PathBuf>)> = BTreeMap::new();
    index_path_packages(meta, &mut index);
    let mut frontier: Vec<(PathBuf, PathBuf)> = index
        .values()
        .flat_map(|(manifest, deps)| deps.iter().map(|d| (d.clone(), manifest.clone())))
        .collect();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut out = BTreeSet::new();
    while let Some((dep, declared_in)) = frontier.pop() {
        let dir = canon(&dep);
        if !seen.insert(dir.clone()) {
            continue;
        }
        if !dir.starts_with(&manifest_dir) {
            let Ok(rel) = dir.strip_prefix(&root) else {
                let text = fs::read_to_string(&declared_in).unwrap_or_default();
                if text.contains(&*dep.to_string_lossy()) || text.contains(&*dir.to_string_lossy())
                {
                    continue; // absolute path: resolves from the mirror too
                }
                return Err(format!(
                    "path dependency {} (declared in {}) resolves outside the repo root {}: a relative path that climbs above the import root cannot be mirrored",
                    dir.display(),
                    declared_in.display(),
                    root.display()
                ));
            };
            out.insert(rel.to_string_lossy().replace('\\', "/"));
        }
        if !index.contains_key(&dir) {
            let m = metadata(&mut state.meta, &dir)?;
            index_path_packages(&m, &mut index);
        }
        let Some((manifest, deps)) = index.get(&dir) else {
            return Err(format!(
                "path dependency {} (declared in {}) is not a package `cargo metadata` lists",
                dir.display(),
                declared_in.display()
            ));
        };
        frontier.extend(deps.iter().map(|d| (d.clone(), manifest.clone())));
    }
    Ok(out)
}

/// Index the `path` dependencies (as `cargo metadata` resolved them, workspace inheritance
/// included) of every package `meta` lists: canonical package dir -> (its manifest, dep dirs).
pub(super) fn index_path_packages(
    meta: &Value,
    index: &mut BTreeMap<PathBuf, (PathBuf, Vec<PathBuf>)>,
) {
    for p in meta["packages"].as_array().into_iter().flatten() {
        let Some(manifest) = p["manifest_path"].as_str().map(PathBuf::from) else {
            continue;
        };
        let Some(dir) = manifest.parent() else {
            continue;
        };
        let dir = sace_host::canonical_plain(dir).unwrap_or_else(|_| dir.to_path_buf());
        let deps = p["dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["path"].as_str())
            .map(PathBuf::from)
            .collect();
        index.entry(dir).or_insert((manifest, deps));
    }
}

/// Content key of every `Cargo.toml` that decides which workspace `pkg_dir` belongs to: its
/// own, its workspace root's, and every manifest between it and the import root (an edited
/// `members` / `exclude`, a new outer `[workspace]`). A changed key invalidates the cached
/// `cargo metadata` and workspace membership, so no adapter restart is needed.
pub(super) fn membership_key(state: &MetaCache, pkg_dir: &Path, ws_root: &Path) -> String {
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    dirs.insert(pkg_dir.to_path_buf());
    dirs.insert(ws_root.to_path_buf());
    for dir in pkg_dir.ancestors().skip(1) {
        if !state
            .roots
            .iter()
            .chain(state.mirror_keys.keys())
            .any(|r| dir.starts_with(r))
        {
            break;
        }
        dirs.insert(dir.to_path_buf());
    }
    let mut s = state
        .mirror_keys
        .iter()
        .find(|(root, _)| pkg_dir.starts_with(root))
        .map_or_else(String::new, |(_, key)| key.clone());
    for d in dirs {
        let h = fs::read(d.join("Cargo.toml")).map_or_else(|_| "-".into(), |b| sha256_hex(&b));
        _ = writeln!(s, "{}={h}", d.display());
    }
    sha256_hex(s.as_bytes())
}

/// Gitignored, untracked build inputs of `dir` worth mirroring, so a crate that
/// `include_str!`s / `include_bytes!`s / `include!`s a generated file does not falsely fail.
/// Never dot-files or dot-dirs (`.env`, `.idea/`), Cargo build output, or the default vendor /
/// build dirs (`node_modules/`, `dist/`, ...). `SACE_RS_MIRROR_IGNORED`: unset / `smart`: files
/// up to 1 MiB, and a wholly ignored directory only while its files fit 512 files / 8 MiB
/// (larger ones are build or data output); `all`: no size limits; `0` / `off`: none.
pub(super) fn ignored_base_files(dir: &Path) -> Vec<String> {
    let mode = std::env::var("SACE_RS_MIRROR_IGNORED")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let (file_cap, dir_files, dir_bytes) = match mode.as_str() {
        "0" | "off" | "false" | "no" => return Vec::new(),
        "all" => (u64::MAX, usize::MAX, u64::MAX),
        _ => (1 << 20, 512, 8 << 20),
    };
    let Some(listed) = sace_host::git_ls_files(
        dir,
        &["--others", "--ignored", "--exclude-standard", "--directory"],
        sace_host::DEFAULT_GIT_TIMEOUT,
    ) else {
        return Vec::new();
    };
    let hidden = |rel: &str| rel.split('/').any(|c| c.starts_with('.'));
    let size = |p: &Path| {
        fs::symlink_metadata(p)
            .ok()
            .filter(fs::Metadata::is_file)
            .map(|m| m.len())
            .filter(|n| *n <= file_cap)
    };
    let mut out = Vec::new();
    for rel in listed.paths {
        let trimmed = rel.trim_end_matches('/');
        if trimmed.is_empty()
            || hidden(trimmed)
            || import::untracked_in_skipped_dir(dir, &format!("{trimmed}/_"))
        {
            continue;
        }
        if !rel.ends_with('/') {
            if size(&dir.join(trimmed)).is_some() {
                out.push(trimmed.to_string());
            }
            continue;
        }
        // A wholly ignored directory: mirrored only while it is small.
        let sub = dir.join(trimmed);
        let mut files = Vec::new();
        walk_tree(&sub, &mut files);
        files.retain(|f| !hidden(f) && !import::untracked_in_skipped_dir(&sub, f));
        let mut keep = Vec::new();
        let mut total = 0u64;
        let mut fits = files.len() <= dir_files;
        for f in &files {
            if !fits {
                break;
            }
            if let Some(n) = size(&sub.join(f)) {
                total = total.saturating_add(n);
                keep.push(format!("{trimmed}/{f}"));
            }
            fits = total <= dir_bytes;
        }
        if fits {
            out.extend(keep);
        } else {
            eprintln!(
                "[sace-adapter-rs] not mirroring ignored dir {trimmed}/ ({} files): over the SACE_RS_MIRROR_IGNORED=smart budget",
                files.len()
            );
        }
    }
    out
}

/// Repository path of a container that is no longer in the snapshot (a whole-file
/// `delete_container`): remembered from an earlier snapshot, else found on disk by its import id
/// (`ctr_<path slug>`).
pub(super) fn deleted_container_path(
    state: &CheckState,
    root: &Path,
    container_id: &str,
) -> Option<String> {
    if let Some(p) = state.ctr_paths.peek(container_id) {
        return Some(compiler_path(p));
    }
    import::walk_rs_files(root).ok()?.into_iter().find(|rel| {
        let stem = rel.strip_suffix(".rs").unwrap_or(rel);
        format!("ctr_{}", crate::extract::sanitize(stem)) == container_id
    })
}

/// Normalize compiler paths for comparison, including canonical Windows paths.
pub(crate) fn compiler_path(path: &str) -> String {
    let path = path.replace('\\', "/");
    if let Some(unc) = path.strip_prefix("//?/UNC/") {
        return format!("//{unc}");
    }
    path.strip_prefix("//?/").map_or(path.clone(), String::from)
}

pub(super) fn compiler_path_is_absolute(path: &str) -> bool {
    path.starts_with('/')
        || matches!(path.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic())
}

pub(super) fn compiler_relative_to<'a>(path: &'a str, base: &Path) -> Option<&'a str> {
    let base = compiler_path(&base.to_string_lossy());
    path.strip_prefix(base.trim_end_matches('/'))?
        .strip_prefix('/')
}

/// Seed the scratch tree with copies and restore files from the previous overlay on reuse.
pub(super) fn sync_base_tree(
    state: &mut CheckState,
    source: &Path,
    manifest_dir: &Path,
    mirror: &Path,
    overlay: &BTreeMap<String, Vec<u8>>,
    deleted: &BTreeSet<String>,
) -> Result<(), String> {
    let watermark = state.mirror_mtime_floor(mirror);
    if let Some(manifests) = state.mirrored_manifests.peek(mirror) {
        let previous = state.last_overlay.peek(mirror).into_iter().flatten();
        for relative in previous.chain(manifests) {
            if overlay.contains_key(relative) || deleted.contains(relative) {
                continue;
            }
            let from = source.join(relative);
            let to = mirror.join(relative);
            if from.is_file() {
                mirror_file(&from, &to, watermark)?;
            } else {
                let _ = fs::remove_file(to);
            }
        }
    } else {
        let mut base: BTreeSet<String> = mirror_base_files(source).into_iter().collect();
        if let Ok(workspace) = manifest_dir.strip_prefix(source)
            && !workspace.as_os_str().is_empty()
        {
            // Preserve nested toolchain pins, lockfiles and Cargo configs even if untracked.
            let prefix = compiler_path(&workspace.to_string_lossy());
            base.extend(
                mirror_base_files(manifest_dir)
                    .into_iter()
                    .map(|file| join_prefix(&prefix, &file)),
            );
        }
        for relative in &base {
            if !overlay.contains_key(relative) && !deleted.contains(relative) {
                mirror_file(&source.join(relative), &mirror.join(relative), watermark)?;
            }
        }
        let mut existing = Vec::new();
        walk_tree(mirror, &mut existing);
        for relative in existing {
            if !base.contains(&relative) && !overlay.contains_key(&relative) {
                let _ = fs::remove_file(mirror.join(relative));
            }
        }
        let manifests = base
            .into_iter()
            .filter(|relative| {
                Path::new(relative)
                    .file_name()
                    .is_some_and(|f| f == "Cargo.toml")
            })
            .collect();
        state
            .mirrored_manifests
            .insert(mirror.to_path_buf(), manifests);
    }
    Ok(())
}

/// Cargo's no-deps metadata identifies workspace members but does not list local patch sources.
/// Treat other in-repo packages as potential prebuilt inputs when caching direct-rustc results.
pub(super) fn possible_dependency_packages<'a>(
    root: &Path,
    source: &Path,
    manifest_dir: &Path,
    meta: &Value,
    files: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<String> {
    let workspace_manifest = manifest_dir.join("Cargo.toml");
    let members: BTreeSet<PathBuf> = meta["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|package| package["manifest_path"].as_str())
        .map(PathBuf::from)
        .map(|manifest| sace_host::canonical_plain(&manifest).unwrap_or(manifest))
        .collect();
    files
        .into_iter()
        .filter(|file| {
            Path::new(file)
                .file_name()
                .is_some_and(|name| name == "Cargo.toml")
        })
        .filter_map(|file| {
            let manifest = source.join(file);
            if manifest == workspace_manifest || members.contains(&manifest) {
                return None;
            }
            let directory = manifest.parent()?.strip_prefix(root).ok()?;
            Some(compiler_path(&directory.to_string_lossy()))
        })
        .collect()
}
