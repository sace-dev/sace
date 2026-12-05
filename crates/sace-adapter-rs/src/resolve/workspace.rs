use super::{ModKey, aux_package, module_key_for_path};
use crate::model::Snapshot;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Cargo packages with Rust source in the import, keyed by their manifest directory.
pub(super) struct WorkspaceCrates {
    root: std::path::PathBuf,
    packages: BTreeMap<std::path::PathBuf, serde_json::Value>,
    libraries: BTreeMap<std::path::PathBuf, (String, String)>,
}

impl WorkspaceCrates {
    pub(super) fn load(
        snap: &Snapshot,
        root: &Path,
        state: &mut crate::check::MetaCache,
    ) -> Option<Self> {
        let root = sace_host::canonical_plain(root).ok()?;
        let parents: BTreeSet<_> = snap
            .containers
            .values()
            .filter(|c| c.language == "rust")
            .filter_map(|c| Path::new(&c.path_meta).parent())
            .collect();
        let mut manifests: BTreeSet<_> = parents
            .iter()
            .filter_map(|parent| {
                parent
                    .ancestors()
                    .map(|dir| root.join(dir))
                    .find(|dir| dir.join("Cargo.toml").is_file())
            })
            .collect();
        // A single package already resolves its own library without invoking Cargo.
        if manifests.len() < 2 {
            return None;
        }
        if root.join("Cargo.toml").is_file() {
            manifests.insert(root.clone());
        }
        let mut packages = BTreeMap::new();
        for dir in manifests {
            if packages.contains_key(&dir) {
                continue;
            }
            let Ok(metadata) = crate::check::metadata(state, &dir) else {
                continue;
            };
            for package in metadata["packages"].as_array().into_iter().flatten() {
                if let Some(dir) = package["manifest_path"]
                    .as_str()
                    .and_then(|path| Path::new(path).parent())
                {
                    packages
                        .entry(dir.to_path_buf())
                        .or_insert_with(|| package.clone());
                }
            }
        }
        let libraries = packages
            .iter()
            .filter_map(|(dir, package)| {
                let target = package["targets"].as_array()?.iter().find(|target| {
                    target["kind"].as_array().is_some_and(|kinds| {
                        kinds
                            .iter()
                            .filter_map(serde_json::Value::as_str)
                            .any(|kind| matches!(kind, "lib" | "rlib" | "dylib" | "proc-macro"))
                    })
                })?;
                let name = target["name"].as_str()?.replace('-', "_");
                let source = Path::new(target["src_path"].as_str()?)
                    .strip_prefix(&root)
                    .ok()?
                    .to_str()?
                    .replace('\\', "/");
                Some((dir.clone(), (name, source)))
            })
            .collect();
        Some(Self {
            root,
            packages,
            libraries,
        })
    }

    fn package(&self, path: &str) -> Option<(&std::path::PathBuf, &serde_json::Value)> {
        self.root
            .join(path)
            .ancestors()
            .skip(1)
            .find_map(|dir| self.packages.get_key_value(dir))
    }

    pub(super) fn module_key(&self, path: &str) -> ModKey {
        let fallback = module_key_for_path(path);
        let Some((_, source)) = self
            .package(path)
            .and_then(|(dir, _)| self.libraries.get(dir))
        else {
            return fallback;
        };
        let Some(directory) = Path::new(source).parent().and_then(Path::to_str) else {
            return fallback;
        };
        if path == source {
            return ModKey {
                krate: directory.to_string(),
                path: Vec::new(),
            };
        }
        if fallback.krate == directory || aux_package(&fallback.krate).is_some() {
            return fallback;
        }
        // Cargo allows library roots outside `src/`. Their out-of-line modules still live
        // alongside the root file and follow the usual `mod.rs` / `name.rs` conventions.
        let Ok(relative) = Path::new(path).strip_prefix(directory) else {
            return fallback;
        };
        if relative == Path::new("build.rs") {
            return fallback;
        }
        let mut key = module_key_for_path(&format!("src/{}", relative.display()));
        key.krate = directory.to_string();
        key
    }

    pub(super) fn library_keys(
        &self,
        path_to_ctr: &BTreeMap<&str, &str>,
        ctr_mod: &BTreeMap<String, ModKey>,
    ) -> BTreeMap<std::path::PathBuf, (String, ModKey)> {
        self.libraries
            .iter()
            .filter_map(|(dir, (name, path))| {
                let key = ctr_mod.get(*path_to_ctr.get(path.as_str())?)?;
                Some((dir.clone(), (name.clone(), key.clone())))
            })
            .collect()
    }

    pub(super) fn add_externs(
        &self,
        snap: &Snapshot,
        ctr_mod: &BTreeMap<String, ModKey>,
        libraries: &BTreeMap<std::path::PathBuf, (String, ModKey)>,
        externs: &mut BTreeMap<String, BTreeMap<String, ModKey>>,
    ) {
        let mut seen = BTreeSet::new();
        for (cid, from) in ctr_mod {
            let Some(container) = snap.containers.get(cid) else {
                continue;
            };
            let path = &container.path_meta;
            if Path::new(path)
                .file_name()
                .is_some_and(|name| name == "build.rs")
            {
                continue;
            }
            let Some((dir, package)) = self.package(path) else {
                continue;
            };
            if !seen.insert((&from.krate, dir)) {
                continue;
            }
            let names = externs.entry(from.krate.clone()).or_default();
            for dep in package["dependencies"].as_array().into_iter().flatten() {
                if dep["kind"] == "build" {
                    continue;
                }
                let Some((name, library)) = dep["path"]
                    .as_str()
                    .and_then(|path| libraries.get(Path::new(path)))
                else {
                    continue;
                };
                let alias = dep["rename"].as_str().unwrap_or(name).replace('-', "_");
                names.insert(alias, library.clone());
            }
            if let Some((name, library)) = libraries.get(dir)
                && from.krate != library.krate
            {
                names.insert(name.clone(), library.clone());
            }
        }
    }
}
