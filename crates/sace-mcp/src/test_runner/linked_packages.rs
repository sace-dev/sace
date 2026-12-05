//! Linked-package escape rewriting (#222 H1) and `[sandbox]` reuse/isolate policy (#222 M5/M7).
//!
//! Keeps `run_tests` sandboxes from importing unedited code out of `repo_root` through:
//! - JS/TS workspace symlinks inside `node_modules` (npm / Yarn / pnpm / bun), and
//! - Python editable-install `.pth` / `__editable__*_finder.py` files, symlinks, and venv
//!   console-script shebangs inside PEP 405 virtualenvs (`pyvenv.cfg`).

use super::overlay::{Overlay, link_any, link_dir};
use super::warm_slot::remove_entry;
use super::{BUILD_OUTPUT_DIRS, SlotWant};
use crate::repo_config::SandboxSection;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Upper bound on text files we inspect for `repo_root` path rewriting (`.pth`, `_finder.py`,
/// and venv console-script shims).
const MAX_REWRITE_BYTES: u64 = 256 * 1024;

const MAX_BIN_SCRIPT_BYTES: u64 = 64 * 1024;

impl Overlay {
    /// Apply `[sandbox]` `reuse` and `isolate` rules from `sace.toml` (#222 M5/M7).
    #[must_use]
    pub(super) fn with_sandbox(mut self, sandbox: &SandboxSection) -> Self {
        for raw in &sandbox.reuse {
            let p = raw.trim_matches('/');
            if p.is_empty() {
                continue;
            }
            self.reuse_paths.insert(p.to_owned());
            if !p.contains('/') {
                self.reuse_names.insert(p.to_owned());
            }
        }
        for raw in &sandbox.isolate {
            let p = raw.trim_matches('/');
            if p.is_empty() {
                continue;
            }
            self.isolated_paths.insert(p.to_owned());
            if !p.contains('/') {
                self.isolated_names.insert(p.to_owned());
            }
        }
        self
    }

    /// Whether `child` (repo-relative path) / `name` (entry basename) is explicitly marked for
    /// reuse in `[sandbox] reuse`. Exact `[sandbox] isolate` paths win over generic name reuse.
    #[must_use]
    pub(super) fn is_reused(&self, child: &str, name: &str) -> bool {
        if self.reuse_paths.contains(child) {
            return true;
        }
        if self.isolated_paths.contains(child) {
            return false;
        }
        self.reuse_names.contains(name)
    }

    /// Whether `child` / `name` should be isolated (omitted instead of symlinked to `repo_root`).
    #[must_use]
    pub(super) fn is_isolated(&self, child: &str, name: &str) -> bool {
        if self.reuse_paths.contains(child) {
            return false;
        }
        if self.isolated_paths.contains(child) {
            return true;
        }
        if self.reuse_names.contains(name) {
            return false;
        }
        self.isolated_names.contains(name) || BUILD_OUTPUT_DIRS.contains(&name)
    }

    /// Link an untouched dependency/package directory, or shallow-mirror it when it holds links or
    /// metadata that would otherwise escape the sandbox back into `repo_root`:
    /// - Composer `vendor/` (`vendor/composer/autoload_*.php` uses `__DIR__`),
    /// - JS/TS `node_modules/` with workspace symlinks into `repo_root`,
    /// - Python virtualenvs (`pyvenv.cfg`) with editable `.pth` / `_finder.py` / symlinks into `repo_root`.
    pub(super) fn link_or_mirror_dep_dir(
        &mut self,
        root: &Path,
        child: &str,
        name: &str,
        src: &Path,
        dst: &Path,
        ws: &Path,
    ) -> Result<(), String> {
        let mut roots = vec![root.to_path_buf()];
        if let Some(deps_ws) = &self.deps_workspace {
            roots.push(deps_ws.clone());
        }
        if name == "vendor" && src.join("composer").is_dir() {
            self.mirror_composer_vendor(src, dst)
        } else if name == "node_modules" && node_modules_has_workspace_links(src, &roots) {
            self.mirror_node_modules(&roots, child, src, dst)
        } else if src.join("pyvenv.cfg").is_file() && venv_has_editable_links(src, &roots) {
            self.mirror_python_venv(&roots, child, src, dst, ws)
        } else {
            if self.link_entry(dst, SlotWant::DirLink(src.to_path_buf()), || {
                link_dir(src, dst)
            })? {
                self.linked_dirs += 1;
            }
            Ok(())
        }
    }

    /// Create workspace symlinks deferred until every target directory / projected package exists
    /// inside `ws` (required on Windows where `sace_host::link_any` skips dangling targets).
    pub(super) fn apply_deferred_links(&mut self) -> Result<(), String> {
        for (dst, target) in std::mem::take(&mut self.deferred_links) {
            self.link_entry(&dst, SlotWant::Link(target.clone()), || {
                link_any(&target, &dst)
            })?;
        }
        Ok(())
    }

    fn mirror_node_modules(
        &mut self,
        roots: &[PathBuf],
        nm_rel: &str,
        src: &Path,
        dst: &Path,
    ) -> Result<(), String> {
        let root_reals = canonical_roots(roots);
        let Ok(src_real) = sace_host::canonical_plain(src) else {
            if self.link_entry(dst, SlotWant::DirLink(src.to_path_buf()), || {
                link_dir(src, dst)
            })? {
                self.linked_dirs += 1;
            }
            return Ok(());
        };
        self.real_dir(dst, false)?;
        let entries = sorted_entries(src)?;
        for ent in entries {
            let name = ent.file_name().to_string_lossy().to_string();
            let child_src = ent.path();
            let child_dst = dst.join(&name);
            let meta = fs::symlink_metadata(&child_src)
                .map_err(|e| format!("stat {}: {e}", child_src.display()))?;
            if meta.file_type().is_symlink() {
                if let Some(target_rel) = workspace_link_rel(&child_src, &root_reals, &src_real) {
                    let rel_target = relative_sandbox_target(nm_rel, &target_rel);
                    self.deferred_links.push((child_dst, rel_target));
                } else if let Ok(target) = fs::read_link(&child_src) {
                    self.link_entry(&child_dst, SlotWant::Link(target.clone()), || {
                        link_any(&target, &child_dst)
                    })?;
                }
            } else if meta.is_dir() {
                if (name.starts_with('@') || name == ".bin")
                    && dir_has_workspace_links(&child_src, &root_reals, &src_real)
                {
                    let scope_rel = format!("{nm_rel}/{name}");
                    self.mirror_node_modules_scope(
                        &child_src,
                        &child_dst,
                        &scope_rel,
                        &root_reals,
                        &src_real,
                    )?;
                } else if self.link_entry(
                    &child_dst,
                    SlotWant::DirLink(child_src.clone()),
                    || link_dir(&child_src, &child_dst),
                )? {
                    self.linked_dirs += 1;
                }
            } else if meta.is_file() {
                self.copy_scaffold(&child_src, &child_dst, &meta)?;
            }
        }
        Ok(())
    }

    fn mirror_node_modules_scope(
        &mut self,
        src: &Path,
        dst: &Path,
        scope_rel: &str,
        root_reals: &[PathBuf],
        nm_real: &Path,
    ) -> Result<(), String> {
        self.real_dir(dst, false)?;
        for ent in sorted_entries(src)? {
            let name = ent.file_name().to_string_lossy().to_string();
            let child_src = ent.path();
            let child_dst = dst.join(&name);
            let meta = fs::symlink_metadata(&child_src)
                .map_err(|e| format!("stat {}: {e}", child_src.display()))?;
            if meta.file_type().is_symlink() {
                if let Some(target_rel) = workspace_link_rel(&child_src, root_reals, nm_real) {
                    let rel_target = relative_sandbox_target(scope_rel, &target_rel);
                    self.deferred_links.push((child_dst, rel_target));
                } else if let Ok(target) = fs::read_link(&child_src) {
                    self.link_entry(&child_dst, SlotWant::Link(target.clone()), || {
                        link_any(&target, &child_dst)
                    })?;
                }
            } else if meta.is_dir() {
                if self.link_entry(&child_dst, SlotWant::DirLink(child_src.clone()), || {
                    link_dir(&child_src, &child_dst)
                })? {
                    self.linked_dirs += 1;
                }
            } else if meta.is_file() {
                self.copy_scaffold(&child_src, &child_dst, &meta)?;
            }
        }
        Ok(())
    }

    fn mirror_python_venv(
        &mut self,
        roots: &[PathBuf],
        venv_rel: &str,
        src: &Path,
        dst: &Path,
        ws: &Path,
    ) -> Result<(), String> {
        let root_reals = canonical_roots(roots);
        let Ok(canon_venv) = sace_host::canonical_plain(src) else {
            if self.link_entry(dst, SlotWant::DirLink(src.to_path_buf()), || {
                link_dir(src, dst)
            })? {
                self.linked_dirs += 1;
            }
            return Ok(());
        };
        let final_root = self.final_ws.as_deref().unwrap_or(ws);
        let final_root_str = sace_host::plain_path(final_root)
            .to_string_lossy()
            .into_owned();
        let prefixes = root_prefixes(roots);
        let sp_dirs: BTreeSet<PathBuf> = venv_site_packages_dirs(src).into_iter().collect();
        let mut sp_ancestors = BTreeSet::new();
        for sp in &sp_dirs {
            for anc in sp.ancestors().skip(1) {
                sp_ancestors.insert(anc.to_path_buf());
            }
        }
        let ctx = VenvMirrorCtx {
            venv_rel,
            root_reals: &root_reals,
            venv_real: &canon_venv,
            prefixes: &prefixes,
            final_root_str: &final_root_str,
            sp_dirs: &sp_dirs,
            sp_ancestors: &sp_ancestors,
        };
        self.mirror_venv_dir(src, dst, Path::new(""), &ctx)
    }

    fn mirror_venv_dir(
        &mut self,
        src: &Path,
        dst: &Path,
        rel_in_venv: &Path,
        ctx: &VenvMirrorCtx<'_>,
    ) -> Result<(), String> {
        self.real_dir(dst, false)?;
        for ent in sorted_entries(src)? {
            let name = ent.file_name().to_string_lossy().to_string();
            let child_src = ent.path();
            let child_dst = dst.join(&name);
            let child_rel = rel_in_venv.join(&name);
            let meta = fs::symlink_metadata(&child_src)
                .map_err(|e| format!("stat {}: {e}", child_src.display()))?;
            if meta.is_dir() {
                if rel_in_venv.as_os_str().is_empty() && (name == "bin" || name == "Scripts") {
                    self.mirror_venv_bin(&child_src, &child_dst, ctx.prefixes, ctx.final_root_str)?;
                } else if ctx.sp_dirs.contains(&child_rel) {
                    let full_rel = format!(
                        "{}/{}",
                        ctx.venv_rel,
                        child_rel.to_string_lossy().replace('\\', "/")
                    );
                    self.mirror_venv_site_packages(&child_src, &child_dst, &full_rel, ctx)?;
                } else if ctx.sp_ancestors.contains(&child_rel) {
                    self.mirror_venv_dir(&child_src, &child_dst, &child_rel, ctx)?;
                } else if self.link_entry(
                    &child_dst,
                    SlotWant::DirLink(child_src.clone()),
                    || link_dir(&child_src, &child_dst),
                )? {
                    self.linked_dirs += 1;
                }
            } else if meta.file_type().is_symlink() {
                if let Ok(target) = fs::read_link(&child_src) {
                    self.link_entry(&child_dst, SlotWant::Link(target.clone()), || {
                        link_any(&target, &child_dst)
                    })?;
                }
            } else if meta.is_file() {
                self.copy_scaffold(&child_src, &child_dst, &meta)?;
            }
        }
        Ok(())
    }

    fn mirror_venv_bin(
        &mut self,
        src: &Path,
        dst: &Path,
        prefixes: &[String],
        final_root_str: &str,
    ) -> Result<(), String> {
        self.real_dir(dst, false)?;
        for ent in sorted_entries(src)? {
            let child_src = ent.path();
            let child_dst = dst.join(ent.file_name());
            let meta = fs::symlink_metadata(&child_src)
                .map_err(|e| format!("stat {}: {e}", child_src.display()))?;
            if meta.file_type().is_symlink() {
                if let Ok(target) = fs::read_link(&child_src) {
                    self.link_entry(&child_dst, SlotWant::Link(target.clone()), || {
                        link_any(&target, &child_dst)
                    })?;
                }
            } else if meta.is_dir() {
                if self.link_entry(&child_dst, SlotWant::DirLink(child_src.clone()), || {
                    link_dir(&child_src, &child_dst)
                })? {
                    self.linked_dirs += 1;
                }
            } else if meta.is_file() {
                if meta.len() <= MAX_BIN_SCRIPT_BYTES
                    && let Ok(bytes) = fs::read(&child_src)
                    && bytes.starts_with(b"#!")
                    && let Ok(text) = std::str::from_utf8(&bytes)
                    && let Some(rewritten) = rewrite_root_text(text, prefixes, final_root_str)
                {
                    self.write_rewritten_file(&child_dst, &rewritten, true)?;
                } else {
                    self.link_entry(&child_dst, SlotWant::DirLink(child_src.clone()), || {
                        link_dir(&child_src, &child_dst)
                    })?;
                }
            }
        }
        Ok(())
    }

    fn mirror_venv_site_packages(
        &mut self,
        src: &Path,
        dst: &Path,
        sp_full_rel: &str,
        ctx: &VenvMirrorCtx<'_>,
    ) -> Result<(), String> {
        self.real_dir(dst, false)?;
        for ent in sorted_entries(src)? {
            let name = ent.file_name().to_string_lossy().to_string();
            let child_src = ent.path();
            let child_dst = dst.join(&name);
            let meta = fs::symlink_metadata(&child_src)
                .map_err(|e| format!("stat {}: {e}", child_src.display()))?;
            if meta.file_type().is_symlink() {
                if let Some(target_rel) =
                    workspace_link_rel(&child_src, ctx.root_reals, ctx.venv_real)
                {
                    let rel_target = relative_sandbox_target(sp_full_rel, &target_rel);
                    self.deferred_links.push((child_dst, rel_target));
                } else if let Ok(target) = fs::read_link(&child_src) {
                    self.link_entry(&child_dst, SlotWant::Link(target.clone()), || {
                        link_any(&target, &child_dst)
                    })?;
                }
            } else if meta.is_dir() {
                if self.link_entry(&child_dst, SlotWant::DirLink(child_src.clone()), || {
                    link_dir(&child_src, &child_dst)
                })? {
                    self.linked_dirs += 1;
                }
            } else if meta.is_file() {
                if is_editable_python_file(&name)
                    && meta.len() <= MAX_REWRITE_BYTES
                    && let Ok(text) = fs::read_to_string(&child_src)
                    && let Some(rewritten) =
                        rewrite_root_text(&text, ctx.prefixes, ctx.final_root_str)
                {
                    self.write_rewritten_file(&child_dst, &rewritten, false)?;
                } else {
                    self.copy_scaffold(&child_src, &child_dst, &meta)?;
                }
            }
        }
        Ok(())
    }

    fn write_rewritten_file(
        &mut self,
        dst: &Path,
        text: &str,
        executable: bool,
    ) -> Result<(), String> {
        let mut hash = sace_model::sha256_hex(text.as_bytes());
        if executable {
            hash.push_str(":x");
        }
        let want = SlotWant::Projected(hash);
        let same_bytes = || fs::read(dst).is_ok_and(|bytes| bytes == text.as_bytes());
        if self.reuse_slot_entry(dst, &want, same_bytes)? {
            return Ok(());
        }
        if fs::symlink_metadata(dst).is_ok() {
            remove_entry(dst)?;
        }
        let mut file =
            fs::File::create_new(dst).map_err(|e| format!("write {}: {e}", dst.display()))?;
        file.write_all(text.as_bytes())
            .map_err(|e| format!("write {}: {e}", dst.display()))?;
        #[cfg(unix)]
        if executable {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("chmod {}: {e}", dst.display()))?;
        }
        self.record_slot_entry(dst, want);
        Ok(())
    }
}

struct VenvMirrorCtx<'a> {
    venv_rel: &'a str,
    root_reals: &'a [PathBuf],
    venv_real: &'a Path,
    prefixes: &'a [String],
    final_root_str: &'a str,
    sp_dirs: &'a BTreeSet<PathBuf>,
    sp_ancestors: &'a BTreeSet<PathBuf>,
}

fn sorted_entries(dir: &Path) -> Result<Vec<fs::DirEntry>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("readdir {}: {e}", dir.display()))?;
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

fn canonical_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter_map(|r| sace_host::canonical_plain(r).ok())
        .collect()
}

fn workspace_link_rel(
    entry_src: &Path,
    root_reals: &[PathBuf],
    skip_prefix: &Path,
) -> Option<String> {
    let target_real = sace_host::canonical_plain(entry_src).ok()?;
    if target_real.starts_with(skip_prefix) {
        return None;
    }
    for root_real in root_reals {
        if let Ok(rel) = target_real.strip_prefix(root_real) {
            return Some(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    None
}

fn dir_has_workspace_links(dir: &Path, root_reals: &[PathBuf], skip_prefix: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for ent in entries.flatten() {
        let p = ent.path();
        if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink())
            && workspace_link_rel(&p, root_reals, skip_prefix).is_some()
        {
            return true;
        }
    }
    false
}

pub(super) fn node_modules_has_workspace_links(src: &Path, roots: &[PathBuf]) -> bool {
    let root_reals = canonical_roots(roots);
    if root_reals.is_empty() {
        return false;
    }
    let Ok(src_real) = sace_host::canonical_plain(src) else {
        return false;
    };
    let Ok(entries) = fs::read_dir(src) else {
        return false;
    };
    for ent in entries.flatten() {
        let p = ent.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if workspace_link_rel(&p, &root_reals, &src_real).is_some() {
                return true;
            }
        } else if meta.is_dir() {
            let name = ent.file_name().to_string_lossy().to_string();
            if (name.starts_with('@') || name == ".bin")
                && dir_has_workspace_links(&p, &root_reals, &src_real)
            {
                return true;
            }
        }
    }
    false
}

fn venv_site_packages_dirs(venv_src: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let win_sp = PathBuf::from("Lib").join("site-packages");
    if fs::symlink_metadata(venv_src.join(&win_sp)).is_ok_and(|m| m.is_dir()) {
        out.push(win_sp);
    }
    for lib in ["lib", "lib64"] {
        let lib_path = venv_src.join(lib);
        if !fs::symlink_metadata(&lib_path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&lib_path) else {
            continue;
        };
        for ent in entries.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if !(name.starts_with("python") || name.starts_with("pypy")) {
                continue;
            }
            let rel = PathBuf::from(lib).join(&name).join("site-packages");
            if fs::symlink_metadata(venv_src.join(&rel)).is_ok_and(|m| m.is_dir()) {
                out.push(rel);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn is_editable_python_file(name: &str) -> bool {
    let ext = Path::new(name).extension();
    ext.is_some_and(|e| e.eq_ignore_ascii_case("pth"))
        || (name.starts_with("__editable__") && ext.is_some_and(|e| e.eq_ignore_ascii_case("py")))
}

pub(super) fn venv_has_editable_links(venv_src: &Path, roots: &[PathBuf]) -> bool {
    let root_reals = canonical_roots(roots);
    if root_reals.is_empty() {
        return false;
    }
    let Ok(venv_real) = sace_host::canonical_plain(venv_src) else {
        return false;
    };
    let prefixes = root_prefixes(roots);
    for sp_rel in venv_site_packages_dirs(venv_src) {
        let Ok(entries) = fs::read_dir(venv_src.join(&sp_rel)) else {
            continue;
        };
        for ent in entries.flatten() {
            let p = ent.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink()
                && workspace_link_rel(&p, &root_reals, &venv_real).is_some()
            {
                return true;
            }
            if meta.is_file() && meta.len() <= MAX_REWRITE_BYTES {
                let name = ent.file_name().to_string_lossy().to_string();
                if is_editable_python_file(&name)
                    && fs::read_to_string(&p)
                        .ok()
                        .is_some_and(|t| rewrite_root_text(&t, &prefixes, "").is_some())
                {
                    return true;
                }
            }
        }
    }
    false
}

pub(super) fn root_prefixes(roots: &[PathBuf]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for root in roots {
        for candidate in [
            sace_host::canonical_plain(root).ok(),
            Some(sace_host::plain_path(root)),
        ]
        .into_iter()
        .flatten()
        {
            let s = candidate.to_string_lossy();
            let trimmed = s.trim_end_matches(['/', '\\']);
            if !trimmed.is_empty() {
                set.insert(trimmed.to_owned());
                if trimmed.contains('\\') {
                    set.insert(trimmed.replace('\\', "/"));
                }
            }
        }
    }
    let mut prefixes: Vec<String> = set.into_iter().collect();
    prefixes.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    prefixes
}

pub(super) fn rewrite_root_text(
    text: &str,
    prefixes: &[String],
    replacement: &str,
) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut changed = false;
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let matched = prefixes.iter().find(|prefix| {
            if !rest.starts_with(prefix.as_str()) {
                return false;
            }
            let after = rest[prefix.len()..].chars().next();
            after.is_none_or(|c| {
                matches!(
                    c,
                    '/' | '\\' | '\n' | '\r' | '\'' | '"' | ' ' | '\t' | ':' | ';' | ',' | ')'
                )
            })
        });
        if let Some(prefix) = matched {
            out.push_str(replacement);
            i += prefix.len();
            changed = true;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    changed.then_some(out)
}

pub(super) fn relative_sandbox_target(from_dir_rel: &str, to_rel: &str) -> PathBuf {
    let from_parts: Vec<&str> = from_dir_rel.split('/').filter(|s| !s.is_empty()).collect();
    let to_parts: Vec<&str> = to_rel.split('/').filter(|s| !s.is_empty()).collect();
    let common = from_parts
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = PathBuf::new();
    for _ in common..from_parts.len() {
        out.push("..");
    }
    for seg in &to_parts[common..] {
        out.push(seg);
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

#[cfg(all(test, unix))]
mod tests;
