//! Multi-language polyglot router: ONE [`LanguageAdapter`] over several per-language adapters,
//! so a single `sace-sgp` server and a single store manage TypeScript + Python + Rust (and any
//! future language) together, with cross-language contracts ([`crate::cross_lang`]) on top.
//!
//! Every call is routed by `SymbolVersion::language` / `Container::language`. Each child only
//! ever sees a sub-snapshot of ITS language (so `tsgo` never reads `.rs` files and `rustc` never
//! reads `.ts` files), with `CrossLangContract` edges stripped; the router adds those edges back
//! (`analyze_symbol`) and checks the contracts across the full polyglot snapshot
//! (`validate_scoped`). A symbol or container of an unregistered language fails closed.
//!
//! An optional FALLBACK route ([`RouterAdapter::register_fallback`], e.g. the built-in `text`
//! passthrough behind `--adapter text=builtin`) only receives the paths it claims that no
//! specific route owns: a registered `rust` / `config` / `markdown` / ... adapter always keeps
//! its own files. Without a fallback, unrouted paths stay unrouted.
//!
//! Pure: no I/O, deterministic `BTreeMap` routing.

use crate::adapter::{LanguageAdapter, SoundnessMode};
use crate::cross_lang;
use sace_model::{ContainerId, Diagnostic, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

/// `(language, repo-relative path) -> may that language import the path?` (see
/// [`RouterAdapter::set_path_filter`]).
pub type PathFilter = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

/// `part` (imported by `language`) without the containers `filter` refuses, their symbols and
/// every edge into them. Shared by [`RouterAdapter`] and adapters that wrap it from the outside
/// (the Markdown overlay), so one `sace.toml` scope applies to every import path.
pub fn scope_snapshot(filter: &PathFilter, language: &str, mut part: Snapshot) -> Snapshot {
    part.containers
        .retain(|_, c| filter(language, &c.path_meta));
    let kept = &part.containers;
    let dropped: BTreeSet<String> = part
        .symbols
        .iter()
        .filter(|(_, sv)| !kept.contains_key(&sv.container_id))
        .map(|(id, _)| id.clone())
        .collect();
    if dropped.is_empty() {
        return part;
    }
    part.symbols.retain(|id, _| !dropped.contains(id));
    for sv in part.symbols.values_mut() {
        sv.refs.retain(|e| !dropped.contains(&e.to));
    }
    for c in part.containers.values_mut() {
        let before = c.members.len();
        c.members.retain(|m| !dropped.contains(m));
        if c.members.len() != before {
            c.rehash();
        }
    }
    part
}

/// Default file-extension → language table used by `import_files` / `language_for_path`
/// (only languages that have a registered adapter are ever used).
const DEFAULT_EXTENSIONS: &[(&str, &str)] = &[
    ("ts", "typescript"),
    ("tsx", "typescript"),
    ("mts", "typescript"),
    ("cts", "typescript"),
    ("py", "python"),
    ("pyi", "python"),
    ("rs", "rust"),
    ("js", "javascript"),
    ("jsx", "javascript"),
    ("mjs", "javascript"),
    ("cjs", "javascript"),
    ("go", "go"),
    ("qnt", "quint"),
    ("swift", "swift"),
    ("lean", "lean"),
    ("vue", "vue"),
    ("svelte", "svelte"),
    ("astro", "astro"),
    ("java", "java"),
    ("kt", "kotlin"),
    ("cs", "csharp"),
    ("php", "php"),
    ("md", "markdown"),
    ("mdc", "markdown"),
    ("css", "css"),
    ("scss", "css"),
    ("sass", "css"),
    ("less", "css"),
    ("html", "html"),
    ("htm", "html"),
    ("svg", "html"),
    ("json", "config"),
    ("jsonc", "config"),
    ("toml", "config"),
    ("yaml", "config"),
    ("yml", "config"),
    ("dockerfile", "config"),
    ("sh", "config"),
    ("bash", "config"),
    ("sql", "sql"),
];

struct Routed {
    adapter: Arc<dyn LanguageAdapter>,
    mode: SoundnessMode,
    discover_import_paths: Option<DiscoverImportPaths>,
}

/// See the module docs.
pub struct RouterAdapter {
    routes: BTreeMap<String, Routed>,
    extensions: BTreeMap<String, String>,
    fallback: Option<String>,
    reserved: BTreeSet<String>,
    label: String,
    path_filter: Option<PathFilter>,
}

impl fmt::Debug for RouterAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let langs: BTreeMap<&str, SoundnessMode> = self
            .routes
            .iter()
            .map(|(l, r)| (l.as_str(), r.mode))
            .collect();
        f.debug_struct("RouterAdapter")
            .field("languages", &langs)
            .field("extensions", &self.extensions)
            .field("fallback", &self.fallback)
            .field("reserved", &self.reserved)
            .field("path_filter", &self.path_filter.is_some())
            .finish_non_exhaustive()
    }
}

impl Default for RouterAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl RouterAdapter {
    pub fn new() -> Self {
        Self {
            routes: BTreeMap::new(),
            extensions: DEFAULT_EXTENSIONS
                .iter()
                .map(|(e, l)| ((*e).to_string(), (*l).to_string()))
                .collect(),
            fallback: None,
            reserved: BTreeSet::new(),
            label: "polyglot".into(),
            path_filter: None,
        }
    }

    /// Restrict which paths each language imports: a path `filter(language, path)` refuses is
    /// routed to no adapter (so it is never imported and a new container there fails closed),
    /// and `import_repo` drops the containers a child imported there, with their symbols and
    /// every edge into them. The repo layout config (`sace.toml` excludes / includes, #142)
    /// supplies it; without one, routing is unchanged.
    pub fn set_path_filter(&mut self, filter: PathFilter) {
        self.path_filter = Some(filter);
    }

    fn admits(&self, language: &str, path: &str) -> bool {
        self.path_filter
            .as_ref()
            .is_none_or(|filter| filter(language, path))
    }

    /// `part` (imported by `language`) without the containers the path filter refuses.
    fn scoped_part(&self, language: &str, part: Snapshot) -> Snapshot {
        match &self.path_filter {
            None => part,
            Some(filter) => scope_snapshot(filter, language, part),
        }
    }

    /// Register `adapter` as the handler of `language` (the name symbols / containers carry),
    /// using the adapter's own soundness mode. Replaces any previous handler of `language`.
    pub fn register(&mut self, language: impl Into<String>, adapter: Box<dyn LanguageAdapter>) {
        let mode = adapter.soundness_mode();
        self.register_with_mode(language, adapter, mode);
    }

    /// [`Self::register`] with an explicit soundness mode for this route.
    pub fn register_with_mode(
        &mut self,
        language: impl Into<String>,
        adapter: Box<dyn LanguageAdapter>,
        mode: SoundnessMode,
    ) {
        self.register_shared_with_mode(language, Arc::from(adapter), mode);
    }

    /// Register a route that can share its adapter with another router.
    pub fn register_shared_with_mode(
        &mut self,
        language: impl Into<String>,
        adapter: Arc<dyn LanguageAdapter>,
        mode: SoundnessMode,
    ) {
        self.routes.insert(
            language.into(),
            Routed {
                adapter,
                mode,
                discover_import_paths: None,
            },
        );
    }

    /// Builder form of [`Self::register`].
    pub fn with(mut self, language: impl Into<String>, adapter: Box<dyn LanguageAdapter>) -> Self {
        self.register(language, adapter);
        self
    }

    /// Map file extension `ext` (without the dot) to `language` for imports and new containers.
    pub fn with_extension(mut self, ext: impl Into<String>, language: impl Into<String>) -> Self {
        self.extensions.insert(ext.into(), language.into());
        self
    }

    /// Register `adapter` as the FALLBACK route of `language` (e.g. the built-in `text`
    /// passthrough): it serves every symbol / container of `language` like any route, but a path
    /// is only routed to it when it claims the path itself (`language_for_path`), no specific
    /// route does, and the extension table does not give the path's extension (any case) to a
    /// registered or [reserved](Self::reserve_language) language. So `.rs` stays `rust`, `.toml`
    /// stays `config`, `.md` stays `markdown` whenever those adapters are configured, and with
    /// no fallback registered every unrouted path keeps failing closed. Replaces any previous
    /// fallback (whose language stays registered as a plain route).
    pub fn register_fallback(
        &mut self,
        language: impl Into<String>,
        adapter: Box<dyn LanguageAdapter>,
    ) {
        let language = language.into();
        self.register(language.clone(), adapter);
        self.fallback = Some(language);
    }

    /// Builder form of [`Self::register_fallback`].
    pub fn with_fallback(
        mut self,
        language: impl Into<String>,
        adapter: Box<dyn LanguageAdapter>,
    ) -> Self {
        self.register_fallback(language, adapter);
        self
    }

    /// Mark `language` as served OUTSIDE this router by a wrapping adapter (e.g. the
    /// `MarkdownOverlay` of `markdown=builtin`): no child (in particular the fallback) is routed
    /// a path whose extension the table maps to it, so the overlay and a child never import the
    /// same file.
    pub fn reserve_language(&mut self, language: impl Into<String>) {
        self.reserved.insert(language.into());
    }

    /// The fallback route's language, if one is registered.
    pub fn fallback(&self) -> Option<&str> {
        self.fallback.as_deref()
    }

    /// Registered language names, sorted.
    pub fn languages(&self) -> Vec<&str> {
        self.routes.keys().map(String::as_str).collect()
    }

    /// The child adapter for `language`.
    pub fn adapter_for(&self, language: &str) -> Option<&dyn LanguageAdapter> {
        self.routes.get(language).map(|r| r.adapter.as_ref())
    }

    fn route(&self, language: &str) -> Result<&dyn LanguageAdapter, String> {
        self.adapter_for(language).ok_or_else(|| {
            format!(
                "no language adapter registered for `{language}` (registered: {})",
                self.languages().join(", ")
            )
        })
    }

    fn language_of_path(&self, path: &str) -> Option<&str> {
        self.language_of_path_unscoped(path)
            .filter(|lang| self.admits(lang, path))
    }

    fn language_of_path_unscoped(&self, path: &str) -> Option<&str> {
        let file = path.rsplit('/').next().unwrap_or(path);
        if file.ends_with(".blade.php") {
            if self.routes.contains_key("html") {
                return Some("html");
            }
            return self.fallback.as_deref().filter(|lang| {
                self.adapter_for(lang)
                    .is_some_and(|adapter| adapter.language_for_path(path).is_some())
            });
        }
        if self.routes.contains_key("config")
            && (matches!(
                file,
                "Dockerfile"
                    | "Makefile"
                    | "GNUmakefile"
                    | ".env.example"
                    | ".gitignore"
                    | ".editorconfig"
            ) || file.starts_with("Dockerfile."))
        {
            return Some("config");
        }
        if let Some(lang) = file
            .rsplit_once('.')
            .and_then(|(_, ext)| self.extensions.get(ext))
        {
            if self.routes.contains_key(lang) {
                return Some(lang.as_str());
            }
            if lang == "javascript" && self.routes.contains_key("typescript") {
                return Some("typescript");
            }
        }
        self.claimed_by_child(path)
    }

    /// Paths the extension table does not route (custom globs, exact file names such as the text
    /// adapter's `flow.txt`, case variants): the registered child claiming the path itself, the
    /// [fallback](Self::register_fallback) last. An extension the table gives to a registered or
    /// [reserved](Self::reserve_language) language stays with that language whatever its case.
    fn claimed_by_child(&self, path: &str) -> Option<&str> {
        fn claims<'a>((lang, r): (&'a String, &Routed), path: &str) -> Option<&'a str> {
            r.adapter
                .language_for_path(path)
                .is_some()
                .then_some(lang.as_str())
        }
        let file = path.rsplit('/').next().unwrap_or(path);
        let owner = file
            .rsplit_once('.')
            .and_then(|(_, ext)| self.extensions.get(&ext.to_ascii_lowercase()))
            .filter(|lang| self.routes.contains_key(*lang) || self.reserved.contains(*lang));
        if let Some(owner) = owner {
            return self
                .routes
                .get_key_value(owner)
                .and_then(|route| claims(route, path));
        }
        let fallback = self.fallback.as_deref();
        self.routes
            .iter()
            .filter(|(lang, _)| Some(lang.as_str()) != fallback)
            .find_map(|route| claims(route, path))
            .or_else(|| {
                fallback
                    .and_then(|f| self.routes.get_key_value(f))
                    .and_then(|route| claims(route, path))
            })
    }

    /// Only the fallback-owned part of the fallback route's own `import_repo`: a container is
    /// kept when no specific route already imported its path (`claimed`) and
    /// [`Self::language_of_path`] assigns it to the fallback.
    fn fallback_part(&self, mut part: Snapshot, claimed: &BTreeSet<String>) -> Snapshot {
        let Some(fallback) = self.fallback.as_deref() else {
            return part;
        };
        part.containers.retain(|_, c| {
            !claimed.contains(&c.path_meta) && self.language_of_path(&c.path_meta) == Some(fallback)
        });
        let kept = &part.containers;
        part.symbols
            .retain(|_, sv| kept.contains_key(&sv.container_id));
        part
    }

    /// The sub-snapshot a single-language child sees: only `language`'s containers and symbols,
    /// every `CrossLangContract` edge stripped (all intra-language refs kept intact).
    pub fn language_slice(snapshot: &Snapshot, language: &str) -> Snapshot {
        let containers = snapshot
            .containers
            .iter()
            .filter(|(_, c)| c.language == language)
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect();
        let symbols = snapshot
            .symbols
            .iter()
            .filter(|(_, sv)| sv.language == language)
            .map(|(id, sv)| (id.clone(), strip_contract_edges(sv)))
            .collect();
        Snapshot {
            snapshot_id: snapshot.snapshot_id.clone(),
            symbols,
            containers,
        }
    }

    /// [`Self::language_slice`] without the copy when `snapshot` already IS that slice: every
    /// container and symbol is of `language` and no symbol carries a `CrossLangContract` edge or
    /// a schema suffix. A single-language closure slice (the common case) is then handed to the
    /// child by reference instead of being cloned on every `analyze_symbol` / `validate_scoped`
    /// / `compute_derived_writes` call.
    pub fn language_view<'a>(
        snapshot: &'a Snapshot,
        language: &str,
    ) -> std::borrow::Cow<'a, Snapshot> {
        let native = snapshot.containers.values().all(|c| c.language == language)
            && snapshot.symbols.values().all(|sv| {
                sv.language == language
                    && !sv.contract.surface.contains(cross_lang::SCHEMA_MARKER)
                    && sv
                        .refs
                        .iter()
                        .all(|e| e.kind != EdgeKind::CrossLangContract)
            });
        if native {
            std::borrow::Cow::Borrowed(snapshot)
        } else {
            std::borrow::Cow::Owned(Self::language_slice(snapshot, language))
        }
    }

    /// `slice` (one validator's view) plus the files of OTHER languages that `adapter` reports
    /// its `ids` read at compile time ([`LanguageAdapter::validation_referenced_paths`], e.g.
    /// Rust `include_str!` targets): each live container of `overlay_snapshot` at such a path is
    /// projected through its OWN route and added as a synthetic `text` input
    /// ([`crate::adapter::materialize_validation_inputs`]). The adapter is only asked when
    /// `overlay_snapshot` holds a file the slice lacks, so a single-language snapshot never pays
    /// for the extra round trip.
    fn with_validation_inputs<'a>(
        &self,
        overlay_snapshot: &Snapshot,
        adapter: &dyn LanguageAdapter,
        slice: std::borrow::Cow<'a, Snapshot>,
        ids: &BTreeSet<SymbolId>,
    ) -> (std::borrow::Cow<'a, Snapshot>, Vec<Diagnostic>) {
        let present: BTreeSet<String> = slice
            .containers
            .values()
            .map(|container| container.path_meta.clone())
            .collect();
        let mut slice = slice;
        let diags = crate::adapter::inject_referenced_validation_inputs(
            &mut slice,
            overlay_snapshot,
            adapter,
            ids,
            |container| !present.contains(&container.path_meta),
            &|cid: &ContainerId| self.project_container(overlay_snapshot, cid),
        );
        (slice, diags)
    }

    /// Merge per-language snapshots into one polyglot snapshot, rejecting any duplicate
    /// `container_id`, `symbol_id` or container `path_meta`; then link every cross-language
    /// contract and recompute `snapshot_id`.
    pub fn merge_language_snapshots(
        mut parts: Vec<(String, Snapshot)>,
    ) -> Result<Snapshot, String> {
        let mut paths: BTreeMap<&str, &str> = BTreeMap::new();
        for (lang, part) in &parts {
            for c in part.containers.values() {
                if let Some(owner) = paths.insert(c.path_meta.as_str(), lang.as_str()) {
                    return Err(format!(
                        "polyglot import: path `{}` imported by both `{owner}` and `{lang}`",
                        c.path_meta
                    ));
                }
            }
        }
        drop(paths);
        let largest_idx = parts
            .iter()
            .enumerate()
            .max_by_key(|(_, (_, part))| part.symbols.len() + part.containers.len())
            .map(|(index, _)| index);
        let mut merged = match largest_idx {
            Some(index) => parts.remove(index).1,
            None => Snapshot::default(),
        };
        for (lang, part) in parts {
            for (cid, c) in part.containers {
                match merged.containers.entry(cid) {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(c);
                    }
                    std::collections::btree_map::Entry::Occupied(slot) => {
                        return Err(format!(
                            "polyglot import: duplicate container_id `{}` (from `{lang}`)",
                            slot.key()
                        ));
                    }
                }
            }
            for (sid, sv) in part.symbols {
                match merged.symbols.entry(sid) {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(sv);
                    }
                    std::collections::btree_map::Entry::Occupied(slot) => {
                        return Err(format!(
                            "polyglot import: duplicate symbol_id `{}` (from `{lang}`)",
                            slot.key()
                        ));
                    }
                }
            }
        }
        cross_lang::link_all_contract_edges(&mut merged);
        merged.compute_id();
        Ok(merged)
    }

    /// Select files before calling a route that supports partial import.
    pub fn set_import_path_discovery(&mut self, language: &str, discover: DiscoverImportPaths) {
        if let Some(route) = self.routes.get_mut(language) {
            route.discover_import_paths = Some(discover);
        }
    }
}

/// `sv` as its native adapter knows it: no `CrossLangContract` edges, no schema suffix on the
/// contract (`version_hash` is recomputed when the contract changes, like a native import).
fn strip_contract_edges(sv: &SymbolVersion) -> SymbolVersion {
    let has_edges = sv
        .refs
        .iter()
        .any(|e| e.kind == EdgeKind::CrossLangContract);
    let has_suffix = sv.contract.surface.contains(cross_lang::SCHEMA_MARKER);
    if !has_edges && !has_suffix {
        return sv.clone();
    }
    let mut out = sv.clone();
    out.refs.retain(|e| e.kind != EdgeKind::CrossLangContract);
    if has_suffix {
        out.contract = cross_lang::strip_schema_suffix(&sv.contract);
        out.rehash();
    }
    out
}

fn router_diag(symbol_id: &str, message: String) -> Diagnostic {
    Diagnostic {
        symbol_id: symbol_id.to_string(),
        line: 1,
        message,
        suggestion: Some(
            "register an adapter for this language (sace-sgp --adapter <lang>=<cmd>)".into(),
        ),
    }
}

mod adapter_impl;

pub use adapter_impl::{DiscoverImportPaths, move_language};

#[cfg(test)]
mod tests;
