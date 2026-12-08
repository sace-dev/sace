//! Browse a single installed dependency through a bounded, read-only adapter parse.

mod layouts;

use crate::write_file::parse_file;
use sace_engine::LanguageAdapter;
use sace_model::SymbolVersion;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 8 * MAX_FILE_BYTES;
const MAX_ENTRIES: usize = 4_096;
const MAX_FILES: usize = 128;
const MAX_TYPE_EXPORT_REQUESTS: usize = 512;
const MAX_SYMBOLS: usize = 40;
const MAX_BODY_BYTES: usize = 4_096;
const MAX_RESULT_SOURCE_BYTES: usize = 32_768;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Language {
    TypeScript,
    Rust,
    Python,
    Lean,
    Php,
    Go,
    Swift,
    Hcl,
}

impl Language {
    const ALL: [Self; 8] = [
        Self::TypeScript,
        Self::Rust,
        Self::Python,
        Self::Lean,
        Self::Php,
        Self::Go,
        Self::Swift,
        Self::Hcl,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::TypeScript => "typescript",
            Self::Rust => "rust",
            Self::Python => "python",
            Self::Lean => "lean",
            Self::Php => "php",
            Self::Go => "go",
            Self::Swift => "swift",
            Self::Hcl => "hcl",
        }
    }

    fn accepts(self, path: &str) -> bool {
        let extension = Path::new(path).extension().and_then(|part| part.to_str());
        match self {
            Self::TypeScript => [".d.ts", ".d.mts", ".d.cts"]
                .iter()
                .any(|suffix| path.ends_with(suffix)),
            Self::Rust => extension == Some("rs"),
            Self::Python => matches!(extension, Some("py" | "pyi")),
            Self::Lean => extension == Some("lean"),
            Self::Php => extension == Some("php"),
            Self::Go => extension == Some("go") && !path.ends_with("_test.go"),
            Self::Swift => extension == Some("swift") && path != "Package.swift",
            Self::Hcl => extension == Some("tf"),
        }
    }
}

#[derive(Debug)]
struct Package {
    language: Language,
    directory: PathBuf,
    version: Option<String>,
    preferred: Vec<String>,
    entry_only: bool,
}

#[derive(Serialize)]
struct Symbol {
    name: String,
    kind: String,
    contract: String,
    path: String,
    line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    body_truncated: bool,
    contract_truncated: bool,
}

#[derive(Serialize)]
pub(crate) struct DependencyRead {
    source: &'static str,
    read_only: bool,
    package: String,
    language: &'static str,
    version: Option<String>,
    files: Vec<String>,
    symbols: Vec<Symbol>,
    truncated: bool,
    unavailable_file_parses: usize,
}

fn path_segment(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-+@~".contains(&byte))
}

fn package_selector(value: &str) -> bool {
    value.len() <= 512 && package_path(value)
}

fn package_path(value: &str) -> bool {
    value.split('/').all(path_segment)
}

fn confined_dir(root: &Path, path: &Path) -> Option<PathBuf> {
    let resolved = sace_host::canonical_plain(path).ok()?;
    (resolved.starts_with(root) && resolved.is_dir()).then_some(resolved)
}

fn confined_file(root: &Path, path: &Path) -> bool {
    sace_host::canonical_plain(path)
        .is_ok_and(|resolved| resolved.starts_with(root) && resolved.is_file())
}

fn read_text(root: &Path, path: &Path, limit: u64) -> Result<String, String> {
    let resolved = sace_host::canonical_plain(path).map_err(|error| error.to_string())?;
    if !resolved.starts_with(root) {
        return Err("source path escapes the installed dependency".into());
    }
    let metadata = fs::symlink_metadata(&resolved).map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err("source is not a regular file within the read budget".into());
    }
    let file = File::open(resolved).map_err(|error| error.to_string())?;
    let mut text = String::new();
    file.take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    if text.len() as u64 > limit {
        return Err("source exceeds the read budget".into());
    }
    Ok(text)
}

fn package_files(package: &Package) -> (Vec<String>, bool) {
    let mut files = package.preferred.clone();
    files.retain(|file| {
        package_path(file)
            && package.language.accepts(file)
            && package.directory.join(file).is_file()
    });
    if package.entry_only {
        return (files, false);
    }
    let mut visited = 0;
    let mut directories = vec![String::new()];
    let mut discovered = BTreeSet::new();
    while let Some(directory) = directories.pop() {
        let Ok(entries) = fs::read_dir(package.directory.join(&directory)) else {
            continue;
        };
        let mut children = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            visited += 1;
            if visited > MAX_ENTRIES {
                break;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !path_segment(&name) || matches!(name.as_str(), "node_modules" | "__pycache__") {
                continue;
            }
            let relative = if directory.is_empty() {
                name
            } else {
                format!("{directory}/{name}")
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() && package.language.accepts(&relative) {
                discovered.insert(relative);
            } else if kind.is_dir() {
                children.push(relative);
            }
        }
        if visited > MAX_ENTRIES {
            break;
        }
        children.sort_unstable_by(|a, b| b.cmp(a));
        directories.extend(children);
    }
    let preferred: BTreeSet<String> = files.iter().cloned().collect();
    files.extend(
        discovered
            .into_iter()
            .filter(|file| !preferred.contains(file)),
    );
    let truncated = files.len() > MAX_FILES || visited > MAX_ENTRIES;
    files.truncate(MAX_FILES);
    (files, truncated)
}

fn limited_body(body: &str) -> (String, bool) {
    let end = body.floor_char_boundary(body.len().min(MAX_BODY_BYTES));
    (body[..end].to_string(), end < body.len())
}

fn matches_symbol(name: &str, query: &str) -> bool {
    name == query
        || (!query.contains(['.', ':', '\\'])
            && name.rsplit(['.', ':', '\\']).next() == Some(query))
}

fn queue_reexports(
    adapter: &dyn LanguageAdapter,
    directory: &Path,
    path: &str,
    declarations: &[&SymbolVersion],
    pending: &mut VecDeque<String>,
    queued: &mut BTreeSet<String>,
    remaining_requests: &mut usize,
) -> bool {
    let requests = declarations
        .iter()
        .filter(|entry| entry.kind == "reexport")
        .flat_map(|entry| adapter.module_requests(entry));
    for request in requests {
        let Some(remaining) = remaining_requests.checked_sub(1) else {
            return true;
        };
        *remaining_requests = remaining;
        if let Some(declaration) = layouts::node_reexport(directory, path, &request)
            && !queued.contains(&declaration)
        {
            if queued.len() >= MAX_FILES {
                return true;
            }
            queued.insert(declaration.clone());
            pending.push_back(declaration);
        }
    }
    false
}

fn append_declarations(
    adapter: &dyn LanguageAdapter,
    path: &str,
    declarations: &[&SymbolVersion],
    symbol: Option<&str>,
    output: &mut Vec<Symbol>,
    budget: &mut usize,
) -> bool {
    for entry in declarations {
        let include = if let Some(symbol) = symbol {
            matches_symbol(&entry.display_name, symbol)
        } else {
            adapter.is_public(entry) || !entry.contract.surface.is_empty()
        };
        if !include {
            continue;
        }
        let (contract, contract_truncated) = limited_body(&entry.contract.surface);
        let body = symbol.map(|_| limited_body(&entry.body));
        let source_bytes = contract.len() + body.as_ref().map_or(0, |(text, _)| text.len());
        if output.len() >= MAX_SYMBOLS || source_bytes > *budget {
            return true;
        }
        *budget -= source_bytes;
        let body_truncated = body.as_ref().is_some_and(|(_, truncated)| *truncated);
        output.push(Symbol {
            name: entry.display_name.clone(),
            kind: entry.kind.clone(),
            contract,
            path: path.to_owned(),
            line: entry.source_line,
            body: body.map(|(body, _)| body),
            body_truncated,
            contract_truncated,
        });
    }
    false
}

fn read_package(
    adapter: &dyn LanguageAdapter,
    package: Package,
    name: &str,
    symbol: Option<&str>,
) -> Result<DependencyRead, String> {
    // Use the native declaration parser even with a TypeScript sidecar configured. A dependency
    // read needs both declaration ASTs and module requests, independently of the repo importer.
    let declaration_parser =
        (package.language == Language::TypeScript).then(sace_adapter_ts::TsAdapter::default);
    let adapter = declaration_parser.as_ref().map_or(adapter, |native| native);
    let (files, mut truncated) = package_files(&package);
    let follow_reexports = package.entry_only && package.language == Language::TypeScript;
    let mut queued: BTreeSet<String> = files.iter().cloned().collect();
    let mut pending = VecDeque::from(files);
    let mut output = DependencyRead {
        source: "dependency",
        read_only: true,
        package: name.into(),
        language: package.language.name(),
        version: package.version,
        files: Vec::new(),
        symbols: Vec::new(),
        truncated: false,
        unavailable_file_parses: 0,
    };
    let mut remaining = MAX_SCAN_BYTES;
    let mut result_budget = MAX_RESULT_SOURCE_BYTES;
    let mut remaining_requests = MAX_TYPE_EXPORT_REQUESTS;
    while let Some(path) = pending.pop_front() {
        if remaining == 0 || output.symbols.len() >= MAX_SYMBOLS {
            truncated = true;
            break;
        }
        let Ok(content) = read_text(
            &package.directory,
            &package.directory.join(&path),
            remaining.min(MAX_FILE_BYTES),
        ) else {
            output.unavailable_file_parses += 1;
            continue;
        };
        remaining -= content.len() as u64;
        output.files.push(path.clone());
        if !follow_reexports
            && let Some(symbol) = symbol
            && !content.contains(symbol.rsplit(['.', ':', '\\']).next().unwrap_or(symbol))
        {
            continue;
        }
        let source = BTreeMap::from([(path.clone(), content)]);
        let Ok(snapshot) = parse_file(adapter, &source, &path) else {
            output.unavailable_file_parses += 1;
            continue;
        };
        if !snapshot
            .containers
            .values()
            .any(|container| container.language == package.language.name())
        {
            output.unavailable_file_parses += 1;
            continue;
        }
        let mut declarations: Vec<_> = snapshot.live_symbols().map(|(_, symbol)| symbol).collect();
        declarations.sort_unstable_by_key(|entry| (entry.order_rank, &entry.display_name));
        if follow_reexports {
            truncated |= queue_reexports(
                adapter,
                &package.directory,
                &path,
                &declarations,
                &mut pending,
                &mut queued,
                &mut remaining_requests,
            );
        }
        truncated |= append_declarations(
            adapter,
            &path,
            &declarations,
            symbol,
            &mut output.symbols,
            &mut result_budget,
        );
    }
    output.truncated = truncated;
    if let Some(symbol) = symbol
        && output.symbols.is_empty()
    {
        let scope = if truncated || output.unavailable_file_parses > 0 {
            "the files available in this bounded read"
        } else {
            "this installed package"
        };
        return Err(format!(
            "symbol {symbol:?} not found in {scope} for {name:?}"
        ));
    }
    Ok(output)
}

pub(crate) fn read(
    adapter: &dyn LanguageAdapter,
    root: &Path,
    selector: &str,
    language: Option<&str>,
) -> Result<DependencyRead, String> {
    let (name, symbol) = selector
        .split_once("::")
        .map_or((selector, None), |(package, symbol)| {
            (package, Some(symbol))
        });
    if !package_selector(name)
        || symbol.is_some_and(|name| {
            name.is_empty() || name.len() > 256 || name.chars().any(char::is_control)
        })
    {
        return Err("expected an installed package name, optionally followed by ::Symbol".into());
    }
    let languages = if let Some(language) = language {
        vec![
            Language::ALL
                .into_iter()
                .find(|candidate| candidate.name() == language)
                .ok_or(
                    "expected language typescript, rust, python, lean, php, go, swift, or hcl",
                )?,
        ]
    } else {
        Language::ALL.to_vec()
    };
    let root = sace_host::canonical_plain(root).map_err(|error| error.to_string())?;
    let mut matches = Vec::new();
    for language in languages {
        matches.extend(layouts::locate(&root, name, language)?);
    }
    match matches.len() {
        0 => Err(format!(
            "no installed dependency named {name:?} found for this checkout"
        )),
        1 => matches.pop().map_or_else(
            || Err("dependency lookup returned no match".into()),
            |package| read_package(adapter, package, name, symbol),
        ),
        _ => Err(format!(
            "multiple installed dependencies match {name:?}; specify --language and, for Rust, name@version"
        )),
    }
}

#[cfg(test)]
mod tests;
