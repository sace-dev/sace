//! Module imports of a Vitest closure. Vitest executes whole modules, so every file a test can
//! run is reached by an `import`, `export from` or `require` specifier: barrels, side-effect
//! imports and `tsconfig` aliases included, none of which symbol reference edges cover. Anything
//! that cannot be resolved here is reported so the closure fails closed.

use super::ClosureDigest;
use super::closure::PathScopeKind;
use super::sparse::is_tsconfig;
use super::vitest::{
    container_text, quoted_literal_byte_len, regex_literal_len, resolve_relative_config_ref,
    scan_quoted_after_ws, strip_js_comments_preserving_strings, word_at,
};
use sace_model::{Container, ContainerId, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const MODULE_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "vue", "svelte",
];

/// Module formats whose imports are not scanned.
const UNSCANNED_EXTENSIONS: &[&str] = &["astro", "mdx"];

/// Calls whose first argument is a module specifier when made on `vi` or `jest`.
const MOCK_CALLS: &[&str] = &["importActual", "importMock", "mock", "doMock", "unmock"];

/// Whether `path` is a source file a JS/TS test runner executes.
pub(super) fn is_js_module_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            MODULE_EXTENSIONS
                .iter()
                .any(|e| e.eq_ignore_ascii_case(ext))
        })
}

fn is_unscanned_module(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            UNSCANNED_EXTENSIONS
                .iter()
                .any(|e| e.eq_ignore_ascii_case(ext))
        })
}

/// Whether `path`, found on disk but not indexed, may load repository files nobody scanned.
pub(crate) fn is_unindexed_module(path: &str) -> bool {
    (is_js_module_path(path) || is_unscanned_module(path))
        && !path.split('/').any(|part| part == "node_modules")
}

/// What a closure walk found besides the containers it added.
pub(super) struct Walk {
    /// Imported files that exist on disk but are not indexed.
    pub(super) disk_imports: BTreeSet<String>,
    /// The first dependency it could not prove, of any kind.
    pub(super) unproven: Option<String>,
    /// The first module import it could not prove: a file that is loaded may be missing.
    pub(super) unproven_import: Option<String>,
}

/// What loading a set of modules reaches ([`ClosureDigest::module_closure`]).
pub(crate) struct ModuleClosure {
    pub(crate) members: BTreeSet<ContainerId>,
    pub(crate) disk_files: BTreeSet<String>,
    /// Why files may be missing from `members`; `None` when every import was followed.
    pub(crate) unproven: Option<String>,
}

impl ClosureDigest {
    /// What loading the modules at `paths` reaches, from them and the global config roots.
    // @sace-calls expand_graph_closure
    // @sace-calls insert_global_roots
    pub(crate) fn module_closure(
        snapshot: &Snapshot,
        repo_root: Option<&Path>,
        paths: &BTreeSet<String>,
        scans: &mut ModuleScans,
    ) -> ModuleClosure {
        let mut members = BTreeSet::new();
        // Seeded before the walk, so what the root configs import is followed too.
        Self::insert_global_roots(snapshot, &mut members);
        members.extend(
            snapshot
                .containers
                .values()
                .filter(|c| paths.contains(&c.path_meta))
                .map(|c| c.container_id.clone()),
        );
        let mut pending = members.iter().cloned().collect();
        let walk = Self::expand_graph_closure(
            snapshot,
            PathScopeKind::Vitest,
            repo_root,
            &mut members,
            &mut pending,
            Some(scans),
        );
        ModuleClosure {
            members,
            disk_files: walk.disk_imports,
            unproven: walk.unproven_import,
        }
    }
}

/// Module specifiers a source names, and whether any of them is computed at run time.
#[derive(Debug, Default)]
struct Specifiers {
    literal: Vec<String>,
    computed: bool,
    /// Every quoted string: setup files, fixtures and the like are named by path, not imported.
    quoted: Vec<String>,
    vite_alias: bool,
}

#[derive(Debug, Default)]
struct ScannedModule {
    body_hashes: Vec<String>,
    specifiers: Specifiers,
}

/// Lexical scans shared by the repeated walks of one sparse closure. Only text-derived data
/// is retained. Each walk resolves it against the aliases, files and stubs of its own slice.
#[derive(Debug, Default)]
pub(crate) struct ModuleScans {
    files: BTreeMap<String, ScannedModule>,
    #[cfg(test)]
    misses: usize,
}

impl ModuleScans {
    fn scan<'a>(
        &mut self,
        path: &str,
        bodies: impl Iterator<Item = &'a SymbolVersion> + Clone,
        vite_config: bool,
    ) -> &Specifiers {
        let cached = self.files.entry(path.to_owned()).or_default();
        if !bodies.clone().map(|s| &s.body_hash).eq(&cached.body_hashes) {
            #[cfg(test)]
            {
                self.misses += 1;
            }
            cached.body_hashes = bodies.clone().map(|s| s.body_hash.clone()).collect();
            cached.specifiers = scan_bodies(bodies, vite_config);
        }
        &cached.specifiers
    }
}

fn scan_bodies<'a>(
    bodies: impl Iterator<Item = &'a SymbolVersion>,
    vite_config: bool,
) -> Specifiers {
    let mut specs = Specifiers::default();
    for symbol in bodies {
        let body = &symbol.body;
        scan_specifiers(body, &mut specs);
        // A `resolve.alias` renames bare specifiers in ways only Vite can evaluate.
        specs.vite_alias |= vite_config
            && body
                .match_indices("alias")
                .any(|(at, _)| word_at(body, at, "alias"));
    }
    specs
}

fn scan_specifiers(source: &str, out: &mut Specifiers) {
    let text = strip_js_comments_preserving_strings(source);
    let mut i = 0usize;
    while let Some(ch) = text.get(i..).and_then(|rest| rest.chars().next()) {
        if matches!(ch, '\'' | '"' | '`') {
            if let Some((literal, _)) = scan_quoted_after_ws(&text[i..])
                && !literal.contains(['*', '$', '\n'])
            {
                out.quoted.push(literal.to_string());
            }
            let len = quoted_literal_byte_len(&text[i..]);
            // An import inside `${..}` is not read.
            out.computed |= ch == '`' && expressions(&text[i..i + len]).any(loads);
            i += len;
            continue;
        }
        if ch == '/'
            && let Some(len) = regex_literal_len(&text[..i], &text[i..])
        {
            // A `/` that was division after all would have swallowed real code.
            out.computed |= loads(&text[i..i + len]);
            i += len;
            continue;
        }
        let keyword = ["from", "import", "require"]
            .iter()
            .chain(MOCK_CALLS)
            .find(|word| word_at(&text, i, word));
        let Some(word) = keyword else {
            i += ch.len_utf8();
            continue;
        };
        let before = text[..i].trim_end();
        i += word.len();
        read_specifier(word, before, text[i..].trim_start(), out);
    }
}

/// Whether skipped code reads like it loads a module.
fn loads(code: &str) -> bool {
    code.contains("import(") || code.contains("require(")
}

/// The `${..}` expressions of the template literal `template`.
fn expressions(template: &str) -> impl Iterator<Item = &str> {
    template.match_indices("${").map(|(at, _)| {
        let code = &template[at + 2..];
        let mut depth = 0usize;
        let end = code.find(|c| match c {
            '{' => {
                depth += 1;
                false
            }
            '}' if depth > 0 => {
                depth -= 1;
                false
            }
            c => c == '}',
        });
        &code[..end.unwrap_or(code.len())]
    })
}

/// `async require(id: string)`: a method that happens to share the name, not a load.
fn declares_member(before: &str, call: &str) -> bool {
    let word = before.rsplit(|c: char| !c.is_ascii_alphabetic()).next();
    let modifier = "async static private public protected override abstract"
        .split(' ')
        .any(|modifier| word == Some(modifier));
    // A typed parameter: `name:` or `name?:` right after the parenthesis.
    let parameter = call
        .strip_prefix('(')
        .map(str::trim_start)
        .and_then(|first| {
            let end = first.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))?;
            (end > 0).then(|| first[end..].trim_start())
        })
        .is_some_and(|after| after.starts_with(':') || after.starts_with("?:"));
    modifier || parameter
}

/// Record what the `word` keyword (preceded by `before`, followed by `rest`) loads.
fn read_specifier(word: &str, before: &str, rest: &str, out: &mut Specifiers) {
    let member = before.ends_with('.');
    if MOCK_CALLS.contains(&word) {
        if before.ends_with("vi.") || before.ends_with("jest.") {
            // Skip a type argument: `vi.importActual<typeof import("x")>("x")`.
            let call = if rest.starts_with('<') {
                rest.find(">(")
                    .and_then(|at| rest.get(at + 1..))
                    .unwrap_or("")
            } else {
                rest
            };
            read_call_argument(call, out);
        }
    } else if member {
        // `Array.from(..)`, `schema.require(..)`: not module loads.
    } else if word == "import" && rest.starts_with(".meta.glob") {
        out.computed = true;
    } else if word != "from" && rest.starts_with('(') {
        if !declares_member(before, rest) {
            read_call_argument(rest, out);
        }
    } else if word != "require"
        && let Some((literal, _)) = scan_quoted_after_ws(rest)
    {
        out.literal.push(literal.to_string());
    }
}

fn read_call_argument(call: &str, out: &mut Specifiers) {
    let Some(argument) = call.strip_prefix('(').map(str::trim_start) else {
        return;
    };
    if argument.starts_with(')') {
        return;
    }
    match scan_quoted_after_ws(argument) {
        Some((literal, used))
            if !(argument.starts_with('`') && literal.contains("${"))
                && argument[used..].trim_start().starts_with([')', ',']) =>
        {
            out.literal.push(literal.to_string());
        }
        _ => out.computed = true,
    }
}

/// One `compilerOptions.paths` entry, its targets already repository-relative.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Alias {
    prefix: String,
    suffix: String,
    wildcard: bool,
    targets: Vec<String>,
}

impl Alias {
    /// The text `*` stands for when `spec` matches this pattern.
    fn captures<'a>(&self, spec: &'a str) -> Option<&'a str> {
        if !self.wildcard {
            return (spec == self.prefix).then_some("");
        }
        spec.strip_prefix(&self.prefix)?.strip_suffix(&self.suffix)
    }
}

/// What the module imports of one file resolve to.
#[derive(Default)]
pub(super) struct Imports {
    pub(super) containers: BTreeSet<ContainerId>,
    /// Imported files that exist on disk but are not indexed.
    pub(super) disk_files: BTreeSet<String>,
    /// Why the imports of this file cannot be proven complete.
    pub(super) error: Option<String>,
}

/// Resolves module specifiers against one snapshot.
pub(super) struct ModuleGraph<'a> {
    repo_root: Option<&'a Path>,
    by_path: BTreeMap<&'a str, &'a Container>,
    aliases: Vec<Alias>,
}

impl<'a> ModuleGraph<'a> {
    pub(super) fn new(snapshot: &'a Snapshot, repo_root: Option<&'a Path>) -> Self {
        let by_path: BTreeMap<&str, &Container> = snapshot
            .containers
            .values()
            .map(|c| (c.path_meta.strip_prefix("./").unwrap_or(&c.path_meta), c))
            .collect();
        let aliases = tsconfig_aliases(snapshot, &by_path);
        Self {
            repo_root,
            by_path,
            aliases,
        }
    }

    /// Resolve every module the file at `path`, made of `bodies`, loads.
    pub(super) fn imports_of<'b>(
        &self,
        path: &str,
        bodies: impl Iterator<Item = &'b SymbolVersion> + Clone,
        scans: Option<&mut ModuleScans>,
    ) -> Imports {
        let mut out = Imports::default();
        let path = path.strip_prefix("./").unwrap_or(path);
        if is_unscanned_module(path) {
            out.error = Some(format!("unscanned_module:{path}"));
        }
        if !is_js_module_path(path) {
            return out;
        }
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        let vite_config = name.starts_with("vite.") || name.starts_with("vitest.");
        let scanned;
        let specs = match scans {
            Some(scans) if bodies.clone().all(|s| !s.body_hash.is_empty()) => {
                scans.scan(path, bodies, vite_config)
            }
            _ => {
                scanned = scan_bodies(bodies, vite_config);
                &scanned
            }
        };
        if specs.vite_alias {
            out.error = Some(format!("vite_alias:{path}"));
        }
        if specs.computed {
            out.error = Some(format!("computed_import:{path}"));
        }
        for spec in &specs.literal {
            if !self.resolve(dir, spec, &mut out) {
                out.error = Some(format!("unresolved_import:{path}:{spec}"));
            }
        }
        // A Vite config names files relative to itself; anything else spells `./` or `../`.
        for quoted in &specs.quoted {
            if vite_config || quoted.starts_with("./") || quoted.starts_with("../") {
                self.add_file(dir, quoted, &mut out);
            }
        }
        // Vitest loads `__mocks__` neighbours of a mocked module without any import.
        for mocks in [join_repo_path(dir, "__mocks__"), Some("__mocks__".into())] {
            self.add_under(mocks.as_deref().unwrap_or_default(), &mut out);
        }
        out
    }

    /// Add what `spec`, imported from `dir`, loads; `false` when it cannot be located.
    // @sace-calls captures
    fn resolve(&self, dir: &str, spec: &str, out: &mut Imports) -> bool {
        let bare = spec.split('?').next().unwrap_or(spec);
        if bare.starts_with('.') {
            return self.add_file(dir, bare, out);
        }
        // Projects may map one alias differently: follow every mapping that matches. A
        // catch-all (`*`, or a bare `baseUrl`) matches external packages too, so it never
        // makes a specifier internal.
        let mut aliased = false;
        let mut found = false;
        for alias in &self.aliases {
            let Some(captured) = alias.captures(bare) else {
                continue;
            };
            aliased |= !(alias.prefix.is_empty() && alias.suffix.is_empty());
            for target in &alias.targets {
                found |= self.add_file("", &target.replacen('*', captured, 1), out);
            }
        }
        if found {
            return true;
        }
        if let Some(package) = self.linked_package_dir(bare) {
            self.add_under(&package, out);
            return true;
        }
        // Another project's mapping may claim the name of an installed package.
        if aliased {
            return self.is_installed(dir, bare);
        }
        !["@/", "~/", "#", "/"].iter().any(|p| bare.starts_with(p))
    }

    /// Add every indexed file below the directory `dir`.
    fn add_under(&self, dir: &str, out: &mut Imports) {
        let prefix = format!("{dir}/");
        out.containers.extend(
            self.by_path
                .range(prefix.as_str()..)
                .take_while(|(path, _)| path.starts_with(&prefix))
                .map(|(_, c)| c.container_id.clone()),
        );
    }

    fn add_file(&self, dir: &str, spec: &str, out: &mut Imports) -> bool {
        let Some(found) = resolve_relative_config_ref(dir, spec, &self.by_path, self.repo_root)
        else {
            return false;
        };
        match self.by_path.get(found.as_str()) {
            Some(c) => out.containers.insert(c.container_id.clone()),
            None => out.disk_files.insert(found),
        };
        true
    }

    /// Whether a `node_modules` visible from `dir` holds the package `spec` names.
    fn is_installed(&self, dir: &str, spec: &str) -> bool {
        let Some(root) = self.repo_root else {
            return false;
        };
        let name = package_name(spec);
        Path::new(dir)
            .ancestors()
            .any(|at| root.join(at).join("node_modules").join(&name).is_dir())
    }

    /// The repository directory a workspace package linked into `node_modules` points at.
    fn linked_package_dir(&self, spec: &str) -> Option<String> {
        let root = self.repo_root?;
        let link = root.join("node_modules").join(package_name(spec));
        if !std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
            return None;
        }
        let target = sace_host::canonical_plain(&link).ok()?;
        let real_root = sace_host::canonical_plain(root).ok()?;
        let inside = target
            .strip_prefix(real_root)
            .ok()?
            .to_string_lossy()
            .replace('\\', "/");
        (!inside.is_empty() && !inside.starts_with("node_modules")).then_some(inside)
    }
}

/// The package part of a bare specifier (`@scope/name/sub` -> `@scope/name`).
fn package_name(spec: &str) -> String {
    let segments = if spec.starts_with('@') { 2 } else { 1 };
    spec.split('/').take(segments).collect::<Vec<_>>().join("/")
}

/// `compilerOptions.paths` (and `baseUrl`) of every indexed `tsconfig*.json`.
fn tsconfig_aliases(snapshot: &Snapshot, by_path: &BTreeMap<&str, &Container>) -> Vec<Alias> {
    let mut aliases = Vec::new();
    for (path, container) in by_path {
        if !is_tsconfig(path) {
            continue;
        }
        let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let Some(config) = container_text(snapshot, container).and_then(|t| parse_jsonc(&t)) else {
            continue;
        };
        let options = &config["compilerOptions"];
        let base_url = options["baseUrl"].as_str();
        let base = join_repo_path(dir, base_url.unwrap_or("."));
        if let Some(base) = base_url.and(base.as_ref()) {
            aliases.push(Alias {
                prefix: String::new(),
                suffix: String::new(),
                wildcard: true,
                targets: vec![format!("{base}/*").trim_start_matches('/').to_string()],
            });
        }
        for (pattern, targets) in options["paths"].as_object().into_iter().flatten() {
            let (prefix, suffix) = pattern.split_once('*').unwrap_or((pattern, ""));
            let targets = targets
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t.as_str())
                .filter_map(|t| base.as_ref().and_then(|b| join_repo_path(b, t)))
                .collect();
            aliases.push(Alias {
                prefix: prefix.to_string(),
                suffix: suffix.to_string(),
                wildcard: pattern.contains('*'),
                targets,
            });
        }
    }
    aliases.sort();
    aliases.dedup();
    aliases
}

/// `rel` applied to `dir`; `None` when it climbs out of the repository.
pub(crate) fn join_repo_path(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    for segment in rel.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// Parse JSON with the comments and trailing commas `tsc` accepts.
fn parse_jsonc(text: &str) -> Option<serde_json::Value> {
    let stripped = strip_js_comments_preserving_strings(text);
    let mut json = String::with_capacity(stripped.len());
    let mut i = 0usize;
    while let Some(ch) = stripped.get(i..).and_then(|rest| rest.chars().next()) {
        if ch == '"' {
            let len = quoted_literal_byte_len(&stripped[i..]);
            json.push_str(&stripped[i..i + len]);
            i += len;
            continue;
        }
        i += ch.len_utf8();
        if ch != ',' || !stripped[i..].trim_start().starts_with(['}', ']']) {
            json.push(ch);
        }
    }
    serde_json::from_str(&json).ok()
}

#[cfg(test)]
mod tests {
    use super::{ModuleGraph, ModuleScans, Specifiers, scan_specifiers};
    use sace_engine::LanguageAdapter;
    use sace_model::{Container, Snapshot};
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn lexical_scan_reuse_still_resolves_against_each_slice_and_invalidates_changed_text() {
        let parser = sace_adapter_ts::TsAdapter::default();
        let source = parser
            .parse_in_memory(
                "src/case.ts",
                "export const pull = () => import('./dep');\nexport const fixture = './seed.json';\n",
            )
            .unwrap();
        let bodies: Vec<_> = source.live_symbols().map(|(_, v)| v).collect();
        let slice = |dependency: &str| {
            Snapshot::from_maps(
                BTreeMap::new(),
                BTreeMap::from([
                    (
                        dependency.to_owned(),
                        Container::new(dependency, "typescript", "file", "src/dep.ts", false),
                    ),
                    (
                        "fixture".to_owned(),
                        Container::new("fixture", "config", "file", "src/seed.json", false),
                    ),
                ]),
            )
        };
        let mut scans = ModuleScans::default();
        for dependency in ["unloaded:src/dep.ts", "dep"] {
            let graph = slice(dependency);
            let observed = ModuleGraph::new(&graph, None).imports_of(
                "src/case.ts",
                bodies.iter().copied(),
                Some(&mut scans),
            );
            assert_eq!(
                observed.containers,
                BTreeSet::from([dependency.to_owned(), "fixture".to_owned()])
            );
            assert_eq!(observed.error, None);
        }
        assert_eq!(scans.misses, 1);

        let changed = parser
            .parse_in_memory("src/case.ts", "export const pull = (path) => import(path);")
            .unwrap();
        let changed: Vec<_> = changed.live_symbols().map(|(_, v)| v).collect();
        let graph = slice("dep");
        let observed = ModuleGraph::new(&graph, None).imports_of(
            "src/case.ts",
            changed.iter().copied(),
            Some(&mut scans),
        );
        assert!(observed.containers.is_empty());
        assert_eq!(
            observed.error.as_deref(),
            Some("computed_import:src/case.ts")
        );
        assert_eq!(scans.misses, 2);
    }

    /// A missed specifier narrows the test workspace past a file the run loads; a spurious
    /// computed one mirrors every source.
    #[test]
    fn specifiers_survive_regexes_jsx_templates_and_namesakes() {
        for (source, literal, computed) in [
            ("const q = /'/; await import('./a');", "./a", false),
            ("const half = x! / 2; await import('./a');", "./a", false),
            ("const half = i++ / 2; require('./a');", "./a", false),
            ("const r = (y) / 2; require('./a');", "./a", false),
            (
                "const el = <p>don't</p>;\nimport x from './a';",
                "./a",
                false,
            ),
            ("const find = s.match(/from \"__ROOT__\\/x\"/g);", "", false),
            ("const code = `import x from \"./${id}/m\"`;", "", false),
            ("throw `no move from \"${a}\" to \"${b}\"`;", "", false),
            ("const text = `${await import(name)}`;", "", true),
            ("class A { async require(id: string) {} }", "", false),
            ("const mod = require(name);", "", true),
            ("const mod = ok ? require(name) : null;", "", true),
        ] {
            let mut found = Specifiers::default();
            scan_specifiers(source, &mut found);
            assert_eq!(found.literal.join(" "), literal, "{source}");
            assert_eq!(found.computed, computed, "{source}");
        }
    }
}
