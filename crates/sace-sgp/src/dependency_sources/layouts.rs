use super::{
    Language, Package, confined_dir, confined_file, package_path, path_segment, read_text,
};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LAYOUT_ENTRIES: usize = 64;
const MAX_CARGO_CANDIDATES: usize = 256;
const CARGO_PACKAGE_MANIFEST_BYTES: u64 = 256 * 1024;
const MAX_CARGO_METADATA_BYTES: u64 = 4 * 1024 * 1024;

pub(super) fn locate(root: &Path, name: &str, language: Language) -> Result<Vec<Package>, String> {
    let found = match language {
        Language::Rust => {
            return rust_packages(root, name, env_path("CARGO_HOME", ".cargo").as_deref());
        }
        Language::TypeScript => node_package(root, name),
        Language::Python => python_package(root, name),
        Language::Lean => lean_package(root, name),
        Language::Php => composer_package(root, name),
        Language::Go => go_package(root, name),
        Language::Swift => swift_package(root, name),
        Language::Hcl => terraform_package(root, name),
    };
    Ok(found.into_iter().collect())
}

fn package(
    language: Language,
    directory: PathBuf,
    version: Option<String>,
    preferred: Vec<String>,
) -> Package {
    Package {
        language,
        directory,
        version,
        preferred,
        entry_only: false,
    }
}

fn manifest(root: &Path, rel: impl AsRef<Path>) -> Option<String> {
    read_text(root, &root.join(rel), MANIFEST_BYTES).ok()
}

fn json(root: &Path, rel: impl AsRef<Path>) -> Option<Value> {
    serde_json::from_str(&manifest(root, rel)?).ok()
}

fn directories(root: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    let mut paths = fs::read_dir(root)
        .ok()
        .into_iter()
        .flatten()
        .take(MAX_LAYOUT_ENTRIES)
        .filter_map(Result::ok)
        .filter_map(|entry| confined_dir(root, &entry.path()))
        .collect::<Vec<_>>();
    paths.sort_unstable();
    paths.dedup();
    paths.into_iter()
}

fn optional_string(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::to_owned)
}

fn preferred_file(name: &str) -> Vec<String> {
    vec![name.to_owned()]
}

fn declaration_path(value: &str) -> Option<String> {
    let relative = value.strip_prefix("./").unwrap_or(value);
    if !package_path(relative) {
        return None;
    }
    if Language::TypeScript.accepts(relative) {
        return Some(relative.to_owned());
    }
    for (suffix, declaration) in [
        (".mjs", ".d.mts"),
        (".cjs", ".d.cts"),
        (".js", ".d.ts"),
        (".jsx", ".d.ts"),
    ] {
        if let Some(stem) = relative.strip_suffix(suffix) {
            return Some(format!("{stem}{declaration}"));
        }
    }
    Some(format!("{relative}/index.d.ts"))
}

/// Resolve an AST-confirmed relative re-export inside one declaration package.
pub(super) fn node_reexport(directory: &Path, importer: &str, request: &str) -> Option<String> {
    if !request.starts_with("./") && !request.starts_with("../") {
        return None;
    }
    let parent = importer.rsplit_once('/').map_or("", |(parent, _)| parent);
    let joined = crate::cargo_manifest::join_relative(parent, request)?;
    let primary = declaration_path(&joined)?;
    let file = (primary == format!("{joined}/index.d.ts")).then(|| format!("{joined}.d.ts"));
    file.into_iter()
        .chain(Some(primary))
        .find(|path| confined_file(directory, &directory.join(path)))
}

fn export_entry<'a>(value: &'a Value, key: &str) -> Option<(&'a Value, Option<String>)> {
    if let Some(entry) = value.get(key) {
        return Some((entry, None));
    }
    if key == "."
        && (value.is_string()
            || value.is_array()
            || value
                .as_object()
                .is_some_and(|obj| !obj.keys().any(|name| name.starts_with('.'))))
    {
        return Some((value, None));
    }
    let patterns = value.as_object()?.iter().filter_map(|(pattern, value)| {
        let (prefix, suffix) = pattern.split_once('*')?;
        let capture = key.strip_prefix(prefix)?.strip_suffix(suffix)?;
        package_path(capture).then_some((prefix.len(), suffix.len(), value, capture))
    });
    patterns
        .max_by_key(|(prefix, suffix, _, _)| (*prefix, *suffix))
        .map(|(_, _, entry, capture)| (entry, Some(capture.to_owned())))
}

fn export_declarations(value: &Value, capture: Option<&str>, out: &mut Vec<String>, depth: usize) {
    if depth >= 12 || out.len() >= 32 {
        return;
    }
    match value {
        Value::String(path) if path.starts_with("./") => {
            let path = if let Some(part) = capture {
                path.replace('*', part)
            } else {
                path.clone()
            };
            if let Some(declaration) = declaration_path(&path)
                && !out.contains(&declaration)
            {
                out.push(declaration);
            }
        }
        Value::Array(entries) => {
            for entry in entries.iter().take(32) {
                export_declarations(entry, capture, out, depth + 1);
            }
        }
        Value::Object(entries) => {
            for (condition, entry) in entries.iter().take(32) {
                if condition == "types" || condition.starts_with("types@") {
                    export_declarations(entry, capture, out, depth + 1);
                }
            }
            for condition in ["import", "require", "node", "default"] {
                if let Some(entry) = entries.get(condition) {
                    export_declarations(entry, capture, out, depth + 1);
                }
            }
        }
        _ => {}
    }
}

fn node_package(root: &Path, name: &str) -> Option<Package> {
    let mut parts = name.splitn(if name.starts_with('@') { 3 } else { 2 }, '/');
    let first = parts.next()?;
    let package_name = if first.starts_with('@') {
        format!("{first}/{}", parts.next()?)
    } else {
        first.to_owned()
    };
    let subpath = parts.next();
    let modules = confined_dir(root, &root.join("node_modules"))?;
    let actual = node_installed(&modules, &package_name, subpath);
    if actual
        .as_ref()
        .is_some_and(|package| !package.preferred.is_empty())
    {
        return actual;
    }
    let types = format!(
        "@types/{}",
        package_name.replace('@', "").replace('/', "__")
    );
    node_installed(&modules, &types, subpath).or(actual)
}

fn node_installed(modules: &Path, name: &str, subpath: Option<&str>) -> Option<Package> {
    let directory = confined_dir(modules, &modules.join(name))?;
    let metadata = json(&directory, "package.json")?;
    if metadata["name"] != name {
        return None;
    }
    let key = subpath.map_or_else(|| ".".into(), |path| format!("./{path}"));
    let exports = metadata.get("exports").filter(|value| !value.is_null());
    let mut preferred = Vec::new();
    if let Some(exports) = exports {
        let (export, capture) = export_entry(exports, &key)?;
        export_declarations(export, capture.as_deref(), &mut preferred, 0);
    }
    if subpath.is_none() {
        for field in ["types", "typings", "main"] {
            if let Some(path) = metadata[field].as_str().and_then(declaration_path)
                && !preferred.contains(&path)
            {
                preferred.push(path);
            }
        }
        preferred.push("index.d.ts".to_owned());
    } else if exports.is_none()
        && let Some(path) = subpath
    {
        preferred.extend([format!("{path}.d.ts"), format!("{path}/index.d.ts")]);
    }
    let mut result = package(
        Language::TypeScript,
        directory,
        optional_string(&metadata, "version"),
        preferred,
    );
    result
        .preferred
        .retain(|path| confined_file(&result.directory, &result.directory.join(path)));
    result.entry_only = subpath.is_some();
    Some(result)
}

pub(super) fn rust_packages(
    root: &Path,
    selector: &str,
    cargo: Option<&Path>,
) -> Result<Vec<Package>, String> {
    let (name, requested) = selector
        .split_once('@')
        .map_or((selector, None), |(name, version)| (name, Some(version)));
    if !path_segment(name) || requested.is_some_and(|version| !path_segment(version)) {
        return Ok(Vec::new());
    }
    let Some(lock) = manifest(root, "Cargo.lock").and_then(|text| text.parse::<toml::Table>().ok())
    else {
        return Ok(Vec::new());
    };
    let versions: BTreeSet<&str> = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter(|entry| entry.get("name").and_then(toml::Value::as_str) == Some(name))
        .filter(|entry| {
            entry
                .get("source")
                .and_then(toml::Value::as_str)
                .is_some_and(|source| source.starts_with("registry+"))
        })
        .filter_map(|entry| entry.get("version")?.as_str())
        .filter(|version| {
            path_segment(version) && requested.is_none_or(|desired| desired == *version)
        })
        .collect();
    if versions.is_empty() {
        return Ok(Vec::new());
    }
    let Some(cargo) = cargo else {
        return Ok(Vec::new());
    };
    let Some(registry) = confined_dir(cargo, &cargo.join("registry/src")) else {
        return Ok(Vec::new());
    };
    let registry_dirs: Vec<_> = directories(&registry).collect();
    if versions.len().saturating_mul(registry_dirs.len()) > MAX_CARGO_CANDIDATES {
        return Err(format!(
            "too many Cargo cache candidates for {selector:?}; specify name@version"
        ));
    }
    let mut results = Vec::new();
    let mut metadata_budget = MAX_CARGO_METADATA_BYTES;
    for version in versions {
        let dirname = format!("{name}-{version}");
        for index in &registry_dirs {
            let Some(directory) = confined_dir(index, &index.join(&dirname)) else {
                continue;
            };
            metadata_budget = metadata_budget
                .checked_sub(CARGO_PACKAGE_MANIFEST_BYTES)
                .ok_or_else(|| format!("Cargo manifest read budget reached for {selector:?}"))?;
            let Ok(text) = read_text(
                &directory,
                &directory.join("Cargo.toml"),
                CARGO_PACKAGE_MANIFEST_BYTES,
            ) else {
                continue;
            };
            let Ok(meta) = text.parse::<toml::Table>() else {
                continue;
            };
            let Some(declaration) = meta.get("package") else {
                continue;
            };
            if declaration.get("name").and_then(toml::Value::as_str) != Some(name)
                || declaration.get("version").and_then(toml::Value::as_str) != Some(version)
            {
                continue;
            }
            let library = meta
                .get("lib")
                .and_then(|lib| lib.get("path"))
                .and_then(toml::Value::as_str)
                .filter(|path| package_path(path));
            results.push(package(
                Language::Rust,
                directory,
                Some(version.to_owned()),
                library.map_or_else(Vec::new, preferred_file),
            ));
        }
    }
    Ok(results)
}

fn env_path(variable: &str, default: &str) -> Option<PathBuf> {
    let path = std::env::var_os(variable)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(sace_host::home_dir()?.join(default)))?;
    trusted_path(&path)
}

fn trusted_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let resolved = sace_host::canonical_plain(path).ok()?;
    resolved.is_dir().then_some(resolved)
}

fn python_package(root: &Path, name: &str) -> Option<Package> {
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return None;
    }
    let module = name.replace('-', "_").replace('.', "/");
    let active = std::env::var_os("VIRTUAL_ENV")
        .filter(|value| !value.is_empty())
        .and_then(|path| trusted_path(Path::new(&path)));
    let common = [".venv", "venv", "env"]
        .into_iter()
        .filter_map(|path| confined_dir(root, &root.join(path)));
    let local = common.chain(directories(root));
    for venv in active.into_iter().chain(local) {
        if !confined_file(&venv, &venv.join("pyvenv.cfg")) {
            continue;
        }
        let lib = confined_dir(&venv, &venv.join("lib"));
        let unix = lib.into_iter().flat_map(|lib| {
            directories(&lib).filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("python"))
            })
        });
        let windows = confined_dir(&venv, &venv.join("Lib")).into_iter();
        for library in unix.chain(windows) {
            let Some(site) = confined_dir(&venv, &library.join("site-packages")) else {
                continue;
            };
            if let Some(directory) = confined_dir(&site, &site.join(&module)) {
                return Some(package(
                    Language::Python,
                    directory,
                    None,
                    vec!["__init__.pyi".into(), "__init__.py".into()],
                ));
            }
            for extension in ["pyi", "py"] {
                let file = format!("{module}.{extension}");
                if confined_file(&site, &site.join(&file)) {
                    let mut result = package(Language::Python, site, None, preferred_file(&file));
                    result.entry_only = true;
                    return Some(result);
                }
            }
        }
    }
    None
}

fn lean_package(root: &Path, name: &str) -> Option<Package> {
    if !path_segment(name) {
        return None;
    }
    let packages = confined_dir(root, &root.join(".lake/packages"))?;
    let directory = confined_dir(&packages, &packages.join(name))?;
    let version = json(root, "lake-manifest.json").and_then(|manifest| {
        manifest["packages"]
            .as_array()?
            .iter()
            .find(|item| item["name"] == name)
            .and_then(|item| optional_string(item, "rev"))
    });
    Some(package(
        Language::Lean,
        directory,
        version,
        preferred_file(&format!("{name}.lean")),
    ))
}

fn composer_package(root: &Path, name: &str) -> Option<Package> {
    let (org, module) = name.split_once('/')?;
    if !path_segment(org) || !path_segment(module) {
        return None;
    }
    let packages = confined_dir(root, &root.join("vendor"))?;
    let metadata = json(&packages, "composer/installed.json")?;
    let entry = metadata
        .as_array()
        .or_else(|| metadata["packages"].as_array())?
        .iter()
        .find(|entry| entry["name"] == name)?;
    let directory = entry
        .get("install-path")
        .and_then(Value::as_str)
        .map_or_else(
            || confined_dir(&packages, &packages.join(name)),
            |path| {
                let install = Path::new(path);
                if install.is_absolute() {
                    return None;
                }
                confined_dir(&packages, &packages.join("composer").join(install))
            },
        )?;
    Some(package(
        Language::Php,
        directory,
        optional_string(entry, "version"),
        Vec::new(),
    ))
}

fn go_pin<'a>(contents: &'a str, name: &str, vendor: bool) -> Option<(&'a str, &'a str)> {
    contents
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let rest = if vendor {
                line.strip_prefix("# ")?
            } else {
                line.trim_start_matches("require ")
            };
            let mut tokens = rest.split_ascii_whitespace();
            let module = tokens.next()?;
            let version = tokens.next()?;
            (version.starts_with('v')
                && path_segment(version)
                && package_path(module)
                && (name == module
                    || name
                        .strip_prefix(module)
                        .is_some_and(|path| path.starts_with('/'))))
            .then_some((module, version))
        })
        .max_by_key(|(module, _)| module.len())
}

fn go_cache_name(path: &str) -> String {
    path.chars().fold(String::new(), |mut result, c| {
        if c.is_ascii_uppercase() {
            result.push('!');
            result.push(c.to_ascii_lowercase());
        } else {
            result.push(c);
        }
        result
    })
}

fn go_package(root: &Path, name: &str) -> Option<Package> {
    if let Some(vendor) = confined_dir(root, &root.join("vendor"))
        && let Some(versions) = manifest(&vendor, "modules.txt")
        && let Some((_, version)) = go_pin(&versions, name, true)
        && let Some(directory) = confined_dir(&vendor, &vendor.join(name))
    {
        return Some(package(
            Language::Go,
            directory,
            Some(version.into()),
            Vec::new(),
        ));
    }
    let dependencies = manifest(root, "go.mod")?;
    let (module, version) = go_pin(&dependencies, name, false)?;
    let package_subdir = name.strip_prefix(module)?.trim_start_matches('/');
    let cache = std::env::var_os("GOMODCACHE")
        .and_then(|path| trusted_path(Path::new(&path)))
        .or_else(|| {
            env_path("GOPATH", "go").and_then(|go| confined_dir(&go, &go.join("pkg/mod")))
        })?;
    let path = cache.join(format!(
        "{}@{}",
        go_cache_name(module),
        go_cache_name(version)
    ));
    let module_dir = confined_dir(&cache, &path)?;
    let directory = confined_dir(&module_dir, &module_dir.join(package_subdir))?;
    Some(package(
        Language::Go,
        directory,
        Some(version.into()),
        Vec::new(),
    ))
}

fn swift_package(root: &Path, name: &str) -> Option<Package> {
    if !path_segment(name) {
        return None;
    }
    let checkouts = confined_dir(root, &root.join(".build/checkouts"))?;
    let resolved = json(root, "Package.resolved");
    let pin = resolved.as_ref().and_then(|resolved| {
        resolved["pins"]
            .as_array()
            .or_else(|| resolved["object"]["pins"].as_array())?
            .iter()
            .find(|pin| {
                pin["identity"]
                    .as_str()
                    .or_else(|| pin["package"].as_str())
                    .is_some_and(|identity| identity.eq_ignore_ascii_case(name))
            })
    });
    let checkout_name = pin
        .and_then(|pin| {
            pin["location"]
                .as_str()
                .or_else(|| pin["repositoryURL"].as_str())
        })
        .and_then(|location| location.trim_end_matches(".git").rsplit('/').next())
        .filter(|name| path_segment(name))
        .unwrap_or(name);
    let directory = confined_dir(&checkouts, &checkouts.join(checkout_name))
        .or_else(|| confined_dir(&checkouts, &checkouts.join(name)))?;
    let version = pin.and_then(|pin| {
        optional_string(&pin["state"], "version")
            .or_else(|| optional_string(&pin["state"], "revision"))
    });
    Some(package(Language::Swift, directory, version, Vec::new()))
}

fn terraform_package(root: &Path, name: &str) -> Option<Package> {
    let modules = confined_dir(root, &root.join(".terraform/modules"))?;
    let registry = json(&modules, "modules.json")?;
    let entry = registry["Modules"]
        .as_array()?
        .iter()
        .find(|entry| entry["Key"] == name || entry["Source"] == name)?;
    let directory = confined_dir(&modules, &root.join(entry["Dir"].as_str()?))?;
    Some(package(
        Language::Hcl,
        directory,
        optional_string(entry, "Version"),
        vec!["variables.tf".into(), "outputs.tf".into(), "main.tf".into()],
    ))
}
