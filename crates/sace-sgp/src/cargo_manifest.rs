//! Cargo manifests (`Cargo.toml`) read with a real TOML parser: what SACE needs to know about a
//! package to reason about its crates — the `[package] name`, its library target (`[lib] name` /
//! `path`, else Cargo's `src/lib.rs` default) and every dependency under the name the dependent's
//! code uses for it (a renamed `key = { package = "…" }` dependency is named by its KEY), with
//! `key.workspace = true` entries resolved against the workspace root's
//! `[workspace.dependencies]`.
//!
//! Both the cross-crate impact check (manifests read from the graph) and the test runner port
//! (manifests read from a checkout) use it, so neither guesses crate names from directory names.

use sace_adapter_rs::cargo_layout::DEFAULT_CARGO_LIB_PATH;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Dependency tables of a manifest (and of each `[target.<cfg>]` table).
const DEPENDENCY_TABLES: &[&str] = &[
    "dependencies",
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
];

/// A parsed `Cargo.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CargoManifest {
    /// `[package] name` (`None`: a virtual workspace manifest).
    pub package: Option<String>,
    /// `[lib] name`.
    pub lib_name: Option<String>,
    /// `[lib] path`, relative to the manifest's directory.
    pub lib_path: Option<String>,
    /// Whether the manifest has a `[lib]` table at all.
    pub has_lib_table: bool,
    /// Whether the manifest has a `[workspace]` table (it is a workspace root).
    pub workspace: bool,
    /// Whether the manifest declares `[patch]` or `[replace]` overrides.
    pub has_patch_or_replace: bool,
    /// Custom `[package] build` value when present and not `false`.
    pub build_script: Option<String>,
    /// Explicit `path` fields declared in `[lib]`, `[[bin]]`, `[[test]]`, `[[bench]]`,
    /// and `[[example]]` target tables.
    pub target_paths: Vec<String>,
    /// Every dependency of every kind and target, in manifest order.
    pub dependencies: Vec<CargoDependency>,
    /// `[workspace.dependencies]`, by key.
    pub workspace_dependencies: BTreeMap<String, CargoDependency>,
}

/// One dependency entry of a manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CargoDependency {
    /// The dependency key (`foo` of `foo = …`).
    pub key: String,
    /// `package = "…"`: the key renames this package.
    pub package: Option<String>,
    /// `path = "…"`, relative to the directory of the manifest declaring it.
    pub path: Option<String>,
    /// `key.workspace = true`: inherited from the workspace root's `[workspace.dependencies]`.
    pub workspace: bool,
}

impl CargoManifest {
    /// Parse manifest `text` (TOML 1.0).
    ///
    /// # Errors
    /// The TOML syntax error, or a `[package]` / `[lib]` / dependency entry of the wrong type.
    pub fn parse(text: &str) -> Result<Self, String> {
        let root: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
        let string = |table: Option<&toml::Value>, key: &str| -> Result<Option<String>, String> {
            match table.and_then(|t| t.get(key)) {
                None => Ok(None),
                Some(toml::Value::String(s)) => Ok(Some(s.clone())),
                Some(other) => Err(format!(
                    "`{key}` must be a string, not {}",
                    other.type_str()
                )),
            }
        };
        let package = root.get("package");
        let lib = root.get("lib");
        if package.is_some_and(|p| !p.is_table()) || lib.is_some_and(|l| !l.is_table()) {
            return Err("`package` and `lib` must be tables".into());
        }
        let lib_path = string(lib, "path")?;
        let mut target_paths = Vec::new();
        if let Some(p) = &lib_path {
            target_paths.push(p.clone());
        }
        for table_key in ["bin", "test", "bench", "example"] {
            let Some(entries) = root.get(table_key) else {
                continue;
            };
            let Some(array) = entries.as_array() else {
                target_paths.push("..".to_string());
                continue;
            };
            for item in array {
                match item.as_table().and_then(|t| t.get("path")) {
                    None => {}
                    Some(toml::Value::String(p)) => target_paths.push(p.clone()),
                    Some(_) => target_paths.push("..".to_string()),
                }
            }
        }
        let mut manifest = Self {
            package: string(package, "name")?,
            lib_name: string(lib, "name")?,
            lib_path,
            has_lib_table: lib.is_some(),
            workspace: root.contains_key("workspace"),
            has_patch_or_replace: root.contains_key("patch") || root.contains_key("replace"),
            build_script: package.and_then(|p| p.get("build")).and_then(|v| match v {
                toml::Value::Boolean(false) => None,
                toml::Value::String(s) => Some(s.clone()),
                other => Some(format!("{other:?}")),
            }),
            target_paths,
            ..Self::default()
        };
        manifest.read_dependencies(&root)?;
        for (_, target) in root
            .get("target")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
        {
            if let Some(target) = target.as_table() {
                manifest.read_dependencies(target)?;
            }
        }
        if let Some(deps) = root
            .get("workspace")
            .and_then(|w| w.get("dependencies"))
            .and_then(toml::Value::as_table)
        {
            for (key, value) in deps {
                let dep = dependency(key, value)?;
                manifest.workspace_dependencies.insert(key.clone(), dep);
            }
        }
        Ok(manifest)
    }

    /// The manifest in directory `dir` of a checkout (`None` when absent or unreadable).
    pub fn read(dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
        Self::parse(&text).ok()
    }

    fn read_dependencies(&mut self, table: &toml::Table) -> Result<(), String> {
        for name in DEPENDENCY_TABLES {
            let Some(deps) = table.get(*name) else {
                continue;
            };
            let deps = deps
                .as_table()
                .ok_or_else(|| format!("`{name}` must be a table"))?;
            for (key, value) in deps {
                self.dependencies.push(dependency(key, value)?);
            }
        }
        Ok(())
    }

    /// Name of the library crate (`[lib] name`, else `[package] name`, `-` as `_`): what a
    /// dependent that does not rename the dependency calls it.
    pub fn crate_name(&self) -> Option<String> {
        self.lib_name
            .as_deref()
            .or(self.package.as_deref())
            .map(|name| name.replace('-', "_"))
    }

    /// The library root relative to the manifest's directory: `[lib] path`, else `src/lib.rs`.
    pub fn lib_root(&self) -> &str {
        self.lib_path.as_deref().unwrap_or(DEFAULT_CARGO_LIB_PATH)
    }

    /// Whether the manifest itself declares a library target (`[lib]`); a package without one
    /// still has a library when `src/lib.rs` exists.
    pub fn declares_lib(&self) -> bool {
        self.has_lib_table || self.lib_path.is_some()
    }
}

impl CargoDependency {
    /// The package this entry names: `package = "…"`, else its key.
    pub fn package_name(&self) -> &str {
        self.package.as_deref().unwrap_or(&self.key)
    }

    /// This entry with `workspace = true` resolved against `workspace` (the workspace root's
    /// manifest) at `workspace_dir`; `own_dir` is the declaring manifest's directory. The
    /// returned `path` is repo-relative (`crates/a`), normalized; `None` when the entry (or its
    /// workspace entry) has no path or the path leaves the repository.
    pub fn resolve(
        &self,
        own_dir: &str,
        workspace: Option<(&str, &CargoManifest)>,
    ) -> (CargoDependency, Option<String>) {
        if self.workspace
            && let Some((ws_dir, ws)) = workspace
            && let Some(inherited) = ws.workspace_dependencies.get(&self.key)
        {
            let path = inherited
                .path
                .as_deref()
                .and_then(|path| join_relative(ws_dir, path));
            let resolved = CargoDependency {
                key: self.key.clone(),
                package: inherited.package.clone(),
                path: inherited.path.clone(),
                workspace: true,
            };
            return (resolved, path);
        }
        let path = self
            .path
            .as_deref()
            .and_then(|path| join_relative(own_dir, path));
        (self.clone(), path)
    }
}

fn dependency(key: &str, value: &toml::Value) -> Result<CargoDependency, String> {
    let mut dep = CargoDependency {
        key: key.to_owned(),
        ..CargoDependency::default()
    };
    match value {
        // `foo = "1.0"`: a registry version requirement.
        toml::Value::String(_) => {}
        toml::Value::Table(table) => {
            let field = |name: &str| match table.get(name) {
                None => Ok(None),
                Some(toml::Value::String(s)) => Ok(Some(s.clone())),
                Some(other) => Err(format!(
                    "dependency `{key}`: `{name}` must be a string, not {}",
                    other.type_str()
                )),
            };
            dep.package = field("package")?;
            dep.path = field("path")?;
            dep.workspace = table
                .get("workspace")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false);
        }
        other => {
            return Err(format!(
                "dependency `{key}` must be a string or a table, not {}",
                other.type_str()
            ));
        }
    }
    Ok(dep)
}

/// Repo-relative directory `rel` resolved from repo-relative directory `dir` (both `/`
/// separated, `""` for the root), normalized without `.` / `..` and without a trailing `/`;
/// `None` when it is absolute or leaves the repository.
pub fn join_relative(dir: &str, rel: &str) -> Option<String> {
    let rel = rel.replace('\\', "/");
    if rel.starts_with('/') || rel.get(1..2) == Some(":") {
        return None;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// A repo-relative directory as a package prefix: `""` for the root, else `dir/`.
pub fn dir_prefix(dir: &str) -> String {
    let dir = dir.trim_end_matches('/');
    if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    }
}

/// One Cargo package of a repository: its directory prefix (`""` or `crates/x/`) and manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoPackage {
    pub prefix: String,
    pub manifest: CargoManifest,
}

/// Every Cargo manifest of a repository by directory prefix (`""` or `crates/x/`), with the
/// package / workspace relations between them.
#[derive(Debug, Clone, Default)]
pub struct CargoManifests {
    manifests: BTreeMap<String, CargoManifest>,
}

impl CargoManifests {
    /// Index `manifests` (directory prefix -> manifest).
    pub fn new(manifests: BTreeMap<String, CargoManifest>) -> Self {
        Self { manifests }
    }

    /// Whether no manifest is known.
    pub fn is_empty(&self) -> bool {
        self.manifests.is_empty()
    }

    /// The packages (manifests with a `[package]`), by prefix.
    pub fn packages(&self) -> impl Iterator<Item = (&str, &CargoManifest)> {
        self.manifests
            .iter()
            .filter(|(_, m)| m.package.is_some())
            .map(|(prefix, m)| (prefix.as_str(), m))
    }

    /// The manifest at directory prefix `prefix`.
    pub fn get(&self, prefix: &str) -> Option<&CargoManifest> {
        self.manifests.get(prefix)
    }

    /// Prefix of the package owning repo-relative file `path`: the nearest enclosing directory
    /// whose manifest has a `[package]`.
    pub fn package_of(&self, path: &str) -> Option<&str> {
        let mut best: Option<&str> = None;
        for (prefix, manifest) in &self.manifests {
            if manifest.package.is_some()
                && path.starts_with(prefix.as_str())
                && best.is_none_or(|b| prefix.len() > b.len())
            {
                best = Some(prefix);
            }
        }
        best
    }

    /// The workspace root (prefix and manifest) governing the manifest at `prefix`: the nearest
    /// enclosing manifest with a `[workspace]` table (the manifest itself included).
    pub fn workspace_of(&self, prefix: &str) -> Option<(&str, &CargoManifest)> {
        self.manifests
            .iter()
            .filter(|(dir, m)| m.workspace && prefix.starts_with(dir.as_str()))
            .max_by_key(|(dir, _)| dir.len())
            .map(|(dir, m)| (dir.as_str(), m))
    }

    /// The names package `dependent` (a prefix) uses for package `target` (a prefix): for each
    /// dependency entry reaching it, its key when it renames the package, else the target's
    /// library crate name (`-` as `_`). Path dependencies match by directory; an entry without a
    /// path matches by package name (a `[patch]` can redirect it to the workspace member).
    pub fn names_for(&self, dependent: &str, target: &str) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let (Some(own), Some(target_manifest)) = (self.get(dependent), self.get(target)) else {
            return names;
        };
        let Some(target_package) = target_manifest.package.as_deref() else {
            return names;
        };
        let target_dir = target.trim_end_matches('/');
        let workspace = self.workspace_of(dependent);
        for dep in &own.dependencies {
            let (resolved, path) = dep.resolve(dependent.trim_end_matches('/'), workspace);
            let reaches = match &path {
                Some(path) => path == target_dir,
                None => resolved.package_name() == target_package,
            };
            if !reaches {
                continue;
            }
            if resolved.package.is_some() {
                names.insert(resolved.key.replace('-', "_"));
            } else if let Some(name) = target_manifest.crate_name() {
                names.insert(name);
            }
        }
        names
    }

    /// Prefixes of the packages that declare a dependency on package `target`, each with the
    /// names it uses for it.
    pub fn dependents_of(&self, target: &str) -> BTreeMap<&str, BTreeSet<String>> {
        self.packages()
            .filter(|(prefix, _)| *prefix != target)
            .filter_map(|(prefix, _)| {
                let names = self.names_for(prefix, target);
                (!names.is_empty()).then_some((prefix, names))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_package_lib_and_every_dependency_kind() {
        let manifest = CargoManifest::parse(
            "[package]\nname = 'my-pkg' # literal strings are TOML too\nversion = \"0.1.0\"\n\
             [lib]\nname = \"core_impl\"\npath = \"lib/root.rs\"\n\
             [dependencies]\nserde = \"1\"\nalias = { package = \"real-name\", path = \"../real\" }\n\
             shared.workspace = true\n\
             [dev-dependencies.helper]\npath = \"../helper\"\n\
             [target.'cfg(unix)'.build-dependencies]\nbuildy = { path = \"../buildy\" }\n\
             [profile.release]\nopt-level = 3\n",
        )
        .unwrap();
        assert_eq!(manifest.package.as_deref(), Some("my-pkg"));
        assert_eq!(manifest.crate_name().as_deref(), Some("core_impl"));
        assert_eq!(manifest.lib_root(), "lib/root.rs");
        assert!(manifest.declares_lib());
        assert!(!manifest.workspace);
        let keys: Vec<&str> = manifest
            .dependencies
            .iter()
            .map(|d| d.key.as_str())
            .collect();
        assert_eq!(keys, ["alias", "serde", "shared", "helper", "buildy"]);
        assert_eq!(manifest.dependencies[0].package_name(), "real-name");
        assert!(manifest.dependencies[2].workspace);
        let bare = CargoManifest::parse("[package]\nname = \"a-b\"\n").unwrap();
        assert_eq!(bare.crate_name().as_deref(), Some("a_b"));
        assert_eq!(bare.lib_root(), "src/lib.rs");
        assert!(!bare.declares_lib());
        assert!(CargoManifest::parse("[package\nname = 1").is_err());
        assert!(CargoManifest::parse("[package]\nname = 1\n").is_err());
    }

    #[test]
    fn joins_relative_paths_inside_the_repository() {
        assert_eq!(
            join_relative("crates/a", "../b").as_deref(),
            Some("crates/b")
        );
        assert_eq!(
            join_relative("", "./crates/x/").as_deref(),
            Some("crates/x")
        );
        assert_eq!(join_relative("crates/a", "../../..").as_deref(), None);
        assert_eq!(join_relative("a", "/abs").as_deref(), None);
        assert_eq!(dir_prefix("crates/a"), "crates/a/");
        assert_eq!(dir_prefix(""), "");
    }

    #[test]
    fn dependents_resolve_renames_lib_names_and_workspace_inheritance() {
        let parse = |text: &str| CargoManifest::parse(text).unwrap();
        let manifests = CargoManifests::new(BTreeMap::from([
            (
                String::new(),
                parse(
                    "[package]\nname = \"root-lib\"\n[workspace]\nmembers = [\"crates/*\"]\n\
                     [workspace.dependencies]\nengine = { path = \"crates/eng\", package = \"sace-eng\" }\n",
                ),
            ),
            (
                "crates/eng/".into(),
                parse("[package]\nname = \"sace-eng\"\n[lib]\nname = \"eng_core\"\n"),
            ),
            (
                "crates/app/".into(),
                parse(
                    "[package]\nname = \"app\"\n[dependencies]\nengine.workspace = true\n\
                     root-lib = { path = \"../..\" }\n\
                     [dev-dependencies]\nsace-eng = { path = \"../eng\" }\n",
                ),
            ),
            (
                "crates/other/".into(),
                parse("[package]\nname = \"other\"\n"),
            ),
        ]));
        assert_eq!(
            manifests.package_of("crates/app/src/lib.rs"),
            Some("crates/app/")
        );
        assert_eq!(manifests.package_of("src/lib.rs"), Some(""));
        assert_eq!(manifests.package_of("scripts/x.rs"), Some(""));
        assert_eq!(manifests.workspace_of("crates/app/").map(|w| w.0), Some(""));
        let eng: Vec<(&str, Vec<String>)> = manifests
            .dependents_of("crates/eng/")
            .into_iter()
            .map(|(p, n)| (p, n.into_iter().collect()))
            .collect();
        // The inherited rename is named by its key; the plain path dependency by `[lib] name`.
        assert_eq!(
            eng,
            [(
                "crates/app/",
                vec!["eng_core".to_owned(), "engine".to_owned()]
            )]
        );
        let root: Vec<&str> = manifests.dependents_of("").into_keys().collect();
        assert_eq!(root, ["crates/app/"]);
        assert_eq!(
            manifests.names_for("crates/app/", ""),
            BTreeSet::from(["root_lib".to_owned()])
        );
        assert!(manifests.dependents_of("crates/other/").is_empty());
    }
}
