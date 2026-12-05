//! Cross-crate soundness of Rust impact selection.
//!
//! The Rust adapter resolves workspace dependency edges (`lib_a::f`, `use lib_a::f as g`, `pub use`
//! re-exports, globs) when it imports with the Cargo workspace, and records every crate's
//! workspace dependencies in its containers' `dep_order`. The reverse walk then reaches callers in
//! dependent crates through ordinary edges, so a `pub` item of a library crate no longer forces a
//! full run by itself.
//!
//! Which crates exist, which of them is a library, and what each dependent CALLS a library are
//! read from the `Cargo.toml` manifests in the graph (never guessed from directory names): the
//! `[package] name`, `[lib] name` / `path`, the root package of a repository (`""`), renamed
//! dependencies (`alias = { package = "real" }`), `key.workspace = true` inheritance and
//! `extern crate real as alias;`. What the graph cannot vouch for still fails closed, per library
//! package `P` whose library items the walk visited:
//!
//! 1. the graph holds no `Cargo.toml` while its Rust files span several packages, a visited item
//!    lies in a file no manifest owns, or a manifest cannot be read: nothing says who uses `P`;
//!    and per dependent: a crate whose manifest depends on `P` but whose files hold no resolved
//!    `dep_order` entry into `P` (an import without `cargo metadata`, a build-only dependency);
//! 2. `P` has dependent crates and a visited item is a macro (`macro_rules!` / `#[proc_macro*]`),
//!    a trait or a trait impl: macro expansion sites and trait-method calls (the trait is in scope
//!    through a file-level `use`, never a symbol edge) are invisible to the graph;
//! 3. a dependent glob-imports `P` (`use p::*`, `use p::prelude::*`) under any of its names for
//!    `P`. A glob through a renamed dependency still resolves as edges, and the trait / macro
//!    items it could bring into scope are rule 2;
//! 4. a visited `pub` method's name is called with method syntax (`.name(`, `. name (`,
//!    `.name::<T>(`, across line breaks) by a symbol of another crate that the walk did not reach;
//! 5. a symbol of a dependent that the walk did not reach names a visited item through a path
//!    rooted at one of its names for `P` and the graph resolved fewer edges into `P`'s items of
//!    that name than distinct such paths, or a file of a dependent imports one from `P` without
//!    a resolved dependency on it (an edge the adapter could not resolve: generated modules,
//!    unknown packages).
//!
//! Rust files no manifest owns can belong to any crate (`#[path]` modules): they are scanned as
//! dependents under every name of `P`. Unresolved edges naming a visited symbol are checked
//! separately by the engine (`coverage_gap`).

use crate::cargo_manifest::{CargoManifest, CargoManifests};
use crate::runner_impact::impl_type_names;
use sace_adapter_rs::cargo_layout::{DEFAULT_CARGO_LIB_PATH, is_proc_macro_body};
use sace_engine::{ObjectStore, StoreError};
use sace_model::{Container, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// At most this many distinct visited `pub` method names are checked for hidden method calls;
/// beyond it the plan falls back.
pub(crate) const MAX_METHOD_NAMES: usize = 256;

/// Package prefix (`""` or `crates/x/`) of a Rust LIBRARY source file `path` (`<pkg>src/...`)
/// by Cargo's default layout, or `None` for files outside a `src/` dir. Only used for graphs that
/// hold no `Cargo.toml` at all, to tell whether their Rust files span more than one package.
pub(crate) fn rust_src_package(path: &str) -> Option<&str> {
    let at = if path.starts_with("src/") {
        0
    } else {
        path.find("/src/")? + 1
    };
    Some(&path[..at])
}

/// Package prefix (`""` or `crates/x/`) of any Rust source `path` by Cargo's default layout: the
/// directory holding its last `src/` component, else its last `tests/` / `examples/` / `benches/`
/// component, else the directory of a `build.rs`. `None` for a file outside every Cargo target
/// layout. Only used for graphs that hold no `Cargo.toml` at all.
pub(crate) fn rust_package(path: &str) -> Option<&str> {
    let comps: Vec<&str> = path.split('/').collect();
    let (file, dirs) = comps.split_last()?;
    let at = dirs.iter().rposition(|c| *c == "src").or_else(|| {
        dirs.iter()
            .rposition(|c| matches!(*c, "tests" | "examples" | "benches"))
    });
    let len = match at {
        Some(i) => dirs[..i].iter().map(|c| c.len() + 1).sum(),
        None if *file == "build.rs" => path.len() - file.len(),
        None => return None,
    };
    Some(&path[..len])
}

/// A display name without the adapter's `#n` duplicate suffix.
fn base_name(display: &str) -> &str {
    display
        .rsplit_once('#')
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(display, |(name, _)| name)
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Byte offsets right after each whole-word occurrence of `word` in `text`.
fn word_ends<'t>(text: &'t str, word: &'t str) -> impl Iterator<Item = usize> + 't {
    text.match_indices(word).filter_map(move |(at, _)| {
        let end = at + word.len();
        let before = text[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let after = text[end..].chars().next().is_none_or(|c| !is_ident_char(c));
        (before && after).then_some(end)
    })
}

/// The path / use-tree text starting at `rest` (`a::b::{c, d::e}`), up to the first character
/// that cannot continue it.
fn path_span(rest: &str) -> &str {
    let end = rest
        .find(|c: char| !(is_ident_char(c) || matches!(c, ':' | '{' | '}' | ',' | '*' | ' ')))
        .unwrap_or(rest.len());
    rest[..end].trim_end()
}

/// Identifiers of the path / use-tree starting at `rest` (`a::b::{c, d::e}`).
fn path_words(rest: &str) -> BTreeSet<&str> {
    path_span(rest)
        .split(|c: char| !is_ident_char(c))
        .filter(|w| !w.is_empty())
        .collect()
}

/// `use` statements of Rust `text`, from the word `use` to the next `;` (string literals and
/// comments included: a spurious match only makes the check more conservative).
fn use_statements(text: &str) -> impl Iterator<Item = &str> {
    word_ends(text, "use").map(move |end| {
        let stop = text[end..].find(';').map_or(text.len(), |i| end + i);
        &text[end..stop]
    })
}

/// The first path segment of a use tree (`::a::b` -> `a`, `{a::*}` -> `""`).
fn use_root(tree: &str) -> &str {
    let tree = tree.trim_start();
    let tree = tree.strip_prefix("::").unwrap_or(tree).trim_start();
    let end = tree.find(|c: char| !is_ident_char(c)).unwrap_or(tree.len());
    &tree[..end]
}

/// `(crate, alias)` of every `extern crate crate as alias;` in `text`.
fn extern_crate_aliases(text: &str) -> Vec<(&str, &str)> {
    word_ends(text, "extern")
        .filter_map(|end| {
            let rest = text[end..].trim_start().strip_prefix("crate")?;
            let stop = rest.find(';')?;
            let mut words = rest[..stop].split_whitespace();
            let name = words.next()?;
            (words.next()? == "as").then_some(())?;
            Some((name, words.next()?))
        })
        .collect()
}

/// Whether `text` calls a method named `method` with method-call syntax: a `.` (not `..`), the
/// name, then `(` or a `::<…>` turbofish, with any whitespace (line breaks included) between.
fn calls_method(text: &str, method: &str) -> bool {
    word_ends(text, method).any(|end| {
        let before = text[..end - method.len()].trim_end();
        let after = text[end..].trim_start();
        before.ends_with('.')
            && !before.ends_with("..")
            && (after.starts_with('(') || after.starts_with("::"))
    })
}

/// Which package a Rust file belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Owner {
    /// The package at this prefix (`""` or `crates/x/`).
    Package(String),
    /// No (readable) manifest owns the file: it may belong to any crate.
    Unknown,
}

/// Where the graph's crate structure comes from.
enum Layout {
    /// The `Cargo.toml` manifests in the graph.
    Manifests {
        manifests: CargoManifests,
        /// Prefixes of manifests that could not be read, with why.
        unreadable: Vec<(String, String)>,
    },
    /// The graph holds no manifest: only Cargo's default layout tells packages apart.
    NoManifests,
}

/// One Rust workspace as the graph sees it.
struct Workspace<'a> {
    /// Rust containers by id.
    containers: BTreeMap<&'a str, &'a Container>,
    /// Owner of each Rust container.
    owner: BTreeMap<&'a str, Owner>,
    /// Every path in the graph (to find a default `src/lib.rs`).
    paths: BTreeSet<&'a str>,
    layout: Layout,
}

impl<'a> Workspace<'a> {
    fn new(all: &'a [Container], layout: Layout) -> Self {
        let containers: BTreeMap<&str, &Container> = all
            .iter()
            .filter(|c| c.language == "rust" || crate::runner_port::has_ext(&c.path_meta, &["rs"]))
            .map(|c| (c.container_id.as_str(), c))
            .collect();
        let owner = containers
            .iter()
            .map(|(id, c)| (*id, Self::owner_in(&layout, &c.path_meta)))
            .collect();
        Self {
            containers,
            owner,
            paths: all.iter().map(|c| c.path_meta.as_str()).collect(),
            layout,
        }
    }

    fn owner_in(layout: &Layout, path: &str) -> Owner {
        match layout {
            Layout::NoManifests => {
                rust_package(path).map_or(Owner::Unknown, |p| Owner::Package(p.to_owned()))
            }
            Layout::Manifests {
                manifests,
                unreadable,
            } => {
                let package = manifests.package_of(path);
                // A closer manifest that could not be read may define the file's real package.
                let shadowed = unreadable.iter().any(|(prefix, _)| {
                    path.starts_with(prefix.as_str())
                        && package.is_none_or(|p| prefix.len() > p.len())
                });
                match package {
                    Some(prefix) if !shadowed => Owner::Package(prefix.to_owned()),
                    _ => Owner::Unknown,
                }
            }
        }
    }

    fn path(&self, container_id: &str) -> &'a str {
        self.containers
            .get(container_id)
            .map_or("", |c| c.path_meta.as_str())
    }

    fn owner(&self, container_id: &str) -> Option<&Owner> {
        self.owner.get(container_id)
    }

    fn manifests(&self) -> Option<&CargoManifests> {
        match &self.layout {
            Layout::Manifests { manifests, .. } => Some(manifests),
            Layout::NoManifests => None,
        }
    }

    /// Whether the symbol in `container_id` is Rust code outside package `pkg`.
    fn foreign(&self, container_id: &str, pkg: &str) -> bool {
        self.owner(container_id)
            .is_some_and(|owner| *owner != Owner::Package(pkg.to_owned()))
    }

    /// Whether `container` has a resolved `dep_order` entry into package `to`.
    fn depends(&self, container: &Container, to: &str) -> bool {
        let to = Owner::Package(to.to_owned());
        container
            .dep_order
            .iter()
            .any(|entry| self.owner(&entry.container_id) == Some(&to))
    }

    /// Whether library package `pkg` (a `manifest`) has a library target.
    fn has_library(&self, pkg: &str, manifest: &CargoManifest) -> bool {
        manifest.declares_lib()
            || self
                .paths
                .contains(format!("{pkg}{DEFAULT_CARGO_LIB_PATH}").as_str())
    }
}

/// Whether `path` of package `pkg` is a file of one of its non-library targets (binaries,
/// integration tests, benches, examples, the build script), which no other crate can import.
fn non_library_target(pkg: &str, path: &str) -> bool {
    let Some(rel) = path.strip_prefix(pkg) else {
        return false;
    };
    rel == "build.rs"
        || rel == "src/main.rs"
        || ["src/bin/", "tests/", "benches/", "examples/"]
            .iter()
            .any(|dir| rel.starts_with(dir))
}

/// The parsed manifests of a graph by directory prefix, and the unreadable ones with why.
type GraphManifests = (BTreeMap<String, CargoManifest>, Vec<(String, String)>);

/// Every `Cargo.toml` of `snapshot_id` (imported by the `config` or `text` adapter), parsed;
/// the ones that cannot be projected or parsed are returned apart, with why.
fn graph_manifests(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    all: &[Container],
) -> Result<GraphManifests, StoreError> {
    let mut manifests = BTreeMap::new();
    let mut unreadable = Vec::new();
    for container in all {
        let Some(prefix) = container
            .path_meta
            .strip_suffix("Cargo.toml")
            .filter(|p| p.is_empty() || p.ends_with('/'))
        else {
            continue;
        };
        let members = store.container_members_in_snapshot(snapshot_id, &container.container_id)?;
        let snap = Snapshot::from_maps(
            members
                .into_iter()
                .map(|sv| (sv.symbol_id.clone(), sv))
                .collect(),
            BTreeMap::from([(container.container_id.clone(), container.clone())]),
        );
        let parsed = crate::repo_config::snapshot::project_text(&snap, &container.container_id)
            .and_then(|text| CargoManifest::parse(&text));
        match parsed {
            Ok(manifest) => {
                manifests.insert(prefix.to_owned(), manifest);
            }
            Err(error) => unreadable.push((prefix.to_owned(), error)),
        }
    }
    Ok((manifests, unreadable))
}

/// `Some(reason)` when a caller of a visited crate-visible Rust item may hide in another
/// workspace crate (see the module docs). `exported`: any key (the engine's external scope) ->
/// visited crate-visible items; they are regrouped by the package their file belongs to.
pub(crate) fn cross_crate_gap(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    exported: &BTreeMap<String, Vec<SymbolVersion>>,
    visited: &BTreeSet<SymbolId>,
) -> Result<Option<String>, StoreError> {
    if exported.values().all(Vec::is_empty) {
        return Ok(None);
    }
    let all = store.list_containers_in_snapshot(snapshot_id, "")?;
    let (manifests, unreadable) = graph_manifests(store, snapshot_id, &all)?;
    let layout = if manifests.is_empty() && unreadable.is_empty() {
        Layout::NoManifests
    } else {
        Layout::Manifests {
            manifests: CargoManifests::new(manifests),
            unreadable,
        }
    };
    let ws = Workspace::new(&all, layout);
    let items: Vec<&SymbolVersion> = exported.values().flatten().collect();
    if ws.manifests().is_none() {
        return Ok(no_manifest_gap(&ws, &items));
    }
    let mut libraries: BTreeMap<String, Vec<&SymbolVersion>> = BTreeMap::new();
    for sv in items {
        let path = ws.path(&sv.container_id);
        match ws.owner(&sv.container_id) {
            Some(Owner::Package(pkg)) => {
                if !non_library_target(pkg, path) {
                    libraries.entry(pkg.clone()).or_default().push(sv);
                }
            }
            Some(Owner::Unknown) => {
                let why = match &ws.layout {
                    Layout::Manifests { unreadable, .. } => unreadable
                        .iter()
                        .find(|(prefix, _)| path.starts_with(prefix.as_str()))
                        .map(|(prefix, error)| {
                            format!(": `{prefix}Cargo.toml` is unreadable ({error})")
                        })
                        .unwrap_or_default(),
                    Layout::NoManifests => String::new(),
                };
                return Ok(Some(format!(
                    "`pub` item `{}` in `{path}` belongs to no Cargo package the graph's manifests \
                     describe{why}, so its callers in other crates cannot be ruled out",
                    sv.display_name
                )));
            }
            None => {}
        }
    }
    for (pkg, items) in &libraries {
        let check = PackageCheck {
            store,
            snapshot_id,
            ws: &ws,
            pkg,
            visited,
        };
        if let Some(reason) = check.gap(items)? {
            return Ok(Some(reason));
        }
    }
    Ok(None)
}

/// Without any `Cargo.toml` in the graph, a visited library item is safe only when every Rust
/// file of the graph lies in its own package (by Cargo's default layout).
fn no_manifest_gap(ws: &Workspace<'_>, items: &[&SymbolVersion]) -> Option<String> {
    items.iter().find_map(|sv| {
        let path = ws.path(&sv.container_id);
        let pkg = rust_src_package(path)?;
        if non_library_target(pkg, path) {
            return None;
        }
        let other = ws.owner.values().find_map(|owner| match owner {
            Owner::Package(p) if p != pkg => Some(p.as_str()),
            _ => None,
        })?;
        let shown = if pkg.is_empty() { "." } else { pkg };
        let other = if other.is_empty() { "." } else { other };
        Some(format!(
            "`pub` item `{}` of library package `{shown}` may be used by other workspace crates \
             (such as `{other}`), but the graph holds no `Cargo.toml` to tell which ones depend on \
             it",
            sv.display_name
        ))
    })
}

/// The cross-crate checks of one library package.
struct PackageCheck<'s> {
    store: &'s dyn ObjectStore,
    snapshot_id: &'s str,
    ws: &'s Workspace<'s>,
    pkg: &'s str,
    visited: &'s BTreeSet<SymbolId>,
}

/// Who may name a library package, and by which names.
struct Namers {
    /// Dependent package prefix -> the names it uses for the library.
    dependents: BTreeMap<String, BTreeSet<String>>,
    /// Every name any namer uses (what Rust files no manifest owns are scanned for).
    all: BTreeSet<String>,
    /// Whether the graph holds Rust files no manifest owns.
    unknown: bool,
}

impl Namers {
    /// The names `owner`'s code may use for the library (empty: it cannot name it).
    fn of(&self, owner: Option<&Owner>) -> Option<&BTreeSet<String>> {
        match owner? {
            Owner::Package(pkg) => self.dependents.get(pkg),
            Owner::Unknown => Some(&self.all),
        }
    }
}

impl PackageCheck<'_> {
    fn shown(&self) -> &str {
        if self.pkg.is_empty() { "." } else { self.pkg }
    }

    fn gap(&self, items: &[&SymbolVersion]) -> Result<Option<String>, StoreError> {
        let Some(manifests) = self.ws.manifests() else {
            return Ok(None);
        };
        let Some(manifest) = manifests.get(self.pkg) else {
            return Ok(None);
        };
        if items.is_empty() || !self.ws.has_library(self.pkg, manifest) {
            return Ok(None);
        }
        let namers = self.namers(manifests, manifest)?;
        if namers.dependents.is_empty() && !namers.unknown {
            return Ok(None);
        }
        let shown = self.shown();
        if let Some(reason) = self.uncovered_dependent(&namers) {
            return Ok(Some(reason));
        }
        let dependent = namers
            .dependents
            .keys()
            .next()
            .map_or("a file no manifest owns", |q| {
                if q.is_empty() { "." } else { q }
            });
        if let Some(reason) = opaque_item(items, shown, dependent) {
            return Ok(Some(reason));
        }
        if let Some(reason) = self.glob_import(&namers)? {
            return Ok(Some(reason));
        }
        if let Some(reason) = self.method_calls(items)? {
            return Ok(Some(reason));
        }
        self.unresolved_paths(items, &namers)
    }

    /// The dependents of this package (from the manifests, plus `extern crate … as …` aliases
    /// in their files) and the names each uses for it.
    fn namers(
        &self,
        manifests: &CargoManifests,
        manifest: &CargoManifest,
    ) -> Result<Namers, StoreError> {
        let mut dependents: BTreeMap<String, BTreeSet<String>> = manifests
            .dependents_of(self.pkg)
            .into_iter()
            .map(|(q, names)| (q.to_owned(), names))
            .collect();
        let unknown = self.ws.owner.values().any(|o| *o == Owner::Unknown);
        let mut all: BTreeSet<String> = dependents.values().flatten().cloned().collect();
        all.extend(manifest.crate_name());
        // `extern crate real as alias;` adds `alias` to the extern prelude of its whole crate.
        for sv in self
            .store
            .grep_in_snapshot(self.snapshot_id, "extern", usize::MAX)?
        {
            Self::add_aliases(
                &sv.body,
                self.ws.owner(&sv.container_id),
                &mut dependents,
                &mut all,
            );
        }
        for (id, container) in &self.ws.containers {
            for import in &container.external_imports {
                Self::add_aliases(import, self.ws.owner(id), &mut dependents, &mut all);
            }
        }
        Ok(Namers {
            dependents,
            all,
            unknown,
        })
    }

    fn add_aliases(
        text: &str,
        owner: Option<&Owner>,
        dependents: &mut BTreeMap<String, BTreeSet<String>>,
        all: &mut BTreeSet<String>,
    ) {
        for (name, alias) in extern_crate_aliases(text) {
            let alias = alias.to_owned();
            match owner {
                Some(Owner::Package(q)) => {
                    if let Some(names) = dependents.get_mut(q)
                        && names.contains(name)
                    {
                        names.insert(alias.clone());
                        all.insert(alias);
                    }
                }
                Some(Owner::Unknown) if all.contains(name) => {
                    all.insert(alias);
                }
                _ => {}
            }
        }
    }

    /// Rule 1 per dependent: a crate whose manifest depends on this package must hold at least
    /// one resolved `dep_order` entry into it, or its cross-crate edges were never resolved.
    fn uncovered_dependent(&self, namers: &Namers) -> Option<String> {
        namers.dependents.keys().find_map(|q| {
            let own = Owner::Package(q.clone());
            let covered = self
                .ws
                .containers
                .iter()
                .any(|(id, c)| self.ws.owner(id) == Some(&own) && self.ws.depends(c, self.pkg));
            (!covered).then(|| {
                let q = if q.is_empty() { "." } else { q.as_str() };
                format!(
                    "package `{q}` depends on library package `{}` in its `Cargo.toml`, but the \
                     graph holds no resolved cross-crate edge from it into `{}` (an import \
                     without the Cargo workspace, or a build-script-only dependency)",
                    self.shown(),
                    self.shown()
                )
            })
        })
    }

    /// Rule 3: a glob import of this package in a dependent (file-level or in a body).
    fn glob_import(&self, users: &Namers) -> Result<Option<String>, StoreError> {
        let pkg = self.pkg;
        let hazard = |text: &str, id: &str, container: &Container| {
            let names = users.of(self.ws.owner(id))?;
            use_statements(text).find_map(|tree| {
                // A root the scan cannot name (`use {a::*};`) counts when the file depends on us.
                let root = use_root(tree);
                let names_us =
                    names.contains(root) || (root.is_empty() && self.ws.depends(container, pkg));
                (tree.contains('*') && names_us).then(|| root.to_string())
            })
        };
        for (id, container) in &self.ws.containers {
            if !self.ws.foreign(id, pkg) {
                continue;
            }
            for import in &container.external_imports {
                if let Some(root) = hazard(import, id, container) {
                    return Ok(Some(self.glob_reason(&container.path_meta, &root)));
                }
            }
        }
        for sv in self
            .store
            .grep_in_snapshot(self.snapshot_id, "::*", usize::MAX)?
        {
            let Some(container) = self.ws.containers.get(sv.container_id.as_str()) else {
                continue;
            };
            if self.ws.foreign(&sv.container_id, pkg)
                && let Some(root) = hazard(&sv.body, &sv.container_id, container)
            {
                return Ok(Some(self.glob_reason(&container.path_meta, &root)));
            }
        }
        Ok(None)
    }

    fn glob_reason(&self, path: &str, root: &str) -> String {
        format!(
            "`{path}` glob-imports `{root}::…::*`, which can bring items of library package `{}` \
             into scope without naming them",
            self.shown()
        )
    }

    /// Rule 4: a visited `pub` method called with method syntax by an unvisited foreign symbol.
    fn method_calls(&self, items: &[&SymbolVersion]) -> Result<Option<String>, StoreError> {
        let methods: BTreeSet<&str> = items
            .iter()
            .filter(|sv| sv.parent_id.is_some() && sv.kind == "function")
            .map(|sv| base_name(&sv.display_name))
            .collect();
        if methods.len() > MAX_METHOD_NAMES {
            return Ok(Some(format!(
                "more than {MAX_METHOD_NAMES} visited `pub` methods of library package `{}` to \
                 check for method calls from other crates",
                self.shown()
            )));
        }
        for method in methods {
            for sv in self
                .store
                .grep_in_snapshot(self.snapshot_id, method, usize::MAX)?
            {
                if self.ws.foreign(&sv.container_id, self.pkg)
                    && !self.visited.contains(&sv.symbol_id)
                    && calls_method(&sv.body, method)
                {
                    return Ok(Some(format!(
                        "`{}` in `{}` calls a method `{method}` that may be the visited `pub` \
                         method of library package `{}` (method calls are not resolved across \
                         crates)",
                        sv.display_name,
                        self.ws.path(&sv.container_id),
                        self.shown()
                    )));
                }
            }
        }
        Ok(None)
    }

    /// Rule 5: a dependent's `name::…::item` path or `use name::…::item` the graph did not
    /// resolve to the visited item.
    fn unresolved_paths(
        &self,
        items: &[&SymbolVersion],
        users: &Namers,
    ) -> Result<Option<String>, StoreError> {
        let mut homes_of: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for sv in items {
            homes_of
                .entry(base_name(&sv.display_name))
                .or_default()
                .insert(sv.container_id.as_str());
        }
        // Visited name -> the distinct `name::…` paths (or use trees) in `text` mentioning it.
        let mentioned =
            |text: &str, names: &BTreeSet<String>| -> BTreeMap<String, BTreeSet<String>> {
                let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                for name in names {
                    for end in word_ends(text, name) {
                        let Some(rest) = text[end..].strip_prefix("::") else {
                            continue;
                        };
                        let path = format!("{name}::{}", path_span(rest));
                        for word in path_words(rest) {
                            if homes_of.contains_key(word) {
                                out.entry(word.to_owned()).or_default().insert(path.clone());
                            }
                        }
                    }
                }
                out
            };
        let mut seen = BTreeSet::new();
        for name in &users.all {
            for sv in
                self.store
                    .grep_in_snapshot(self.snapshot_id, &format!("{name}::"), usize::MAX)?
            {
                if !seen.insert(sv.symbol_id.clone())
                    || !self.ws.foreign(&sv.container_id, self.pkg)
                    || self.visited.contains(&sv.symbol_id)
                {
                    continue;
                }
                let Some(names) = users.of(self.ws.owner(&sv.container_id)) else {
                    continue;
                };
                let mentions = mentioned(&sv.body, names);
                if mentions.is_empty() {
                    continue;
                }
                let resolved = self.resolved_into_package(&sv)?;
                if let Some((item, paths)) = mentions.iter().find(|(item, paths)| {
                    paths.len() > resolved.get(item.as_str()).map_or(0, BTreeSet::len)
                }) {
                    let root = paths
                        .iter()
                        .next()
                        .and_then(|path| path.split("::").next())
                        .unwrap_or(name);
                    return Ok(Some(format!(
                        "`{}` in `{}` names `{root}::…::{item}`, but the graph holds no edge from \
                         it to the visited item of library package `{}`",
                        sv.display_name,
                        self.ws.path(&sv.container_id),
                        self.shown()
                    )));
                }
            }
        }
        for (id, container) in &self.ws.containers {
            if !self.ws.foreign(id, self.pkg) {
                continue;
            }
            let Some(names) = users.of(self.ws.owner(id)) else {
                continue;
            };
            for import in &container.external_imports {
                for tree in use_statements(import) {
                    let root = use_root(tree);
                    if !names.contains(root) {
                        continue;
                    }
                    let unresolved = mentioned(tree, names).into_keys().find(|item| {
                        !container.dep_order.iter().any(|entry| {
                            homes_of
                                .get(item.as_str())
                                .is_some_and(|homes| homes.contains(entry.container_id.as_str()))
                        })
                    });
                    if let Some(item) = unresolved {
                        return Ok(Some(format!(
                            "`{}` imports `{root}::…::{item}`, but the graph resolved no \
                             dependency on the visited item of library package `{}`",
                            container.path_meta,
                            self.shown()
                        )));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Base name -> the distinct items OF THIS PACKAGE `sv` has a resolved edge to: a mention
    /// is accounted for only by an edge into this package (`a::inner::f` resolved to `inner`'s
    /// own `f`), never by an unrelated item that happens to share the name (`Vec::new`).
    fn resolved_into_package(
        &self,
        sv: &SymbolVersion,
    ) -> Result<BTreeMap<String, BTreeSet<SymbolId>>, StoreError> {
        let targets: BTreeSet<SymbolId> = sv
            .refs
            .iter()
            .filter(|edge| edge.kind != EdgeKind::Unresolved)
            .map(|edge| edge.to.clone())
            .collect();
        let own = Owner::Package(self.pkg.to_owned());
        let mut out: BTreeMap<String, BTreeSet<SymbolId>> = BTreeMap::new();
        for target in self
            .store
            .get_symbols_in_snapshot(self.snapshot_id, &targets)?
            .into_values()
        {
            if self.ws.owner(&target.container_id) == Some(&own) {
                out.entry(base_name(&target.display_name).to_owned())
                    .or_default()
                    .insert(target.symbol_id);
            }
        }
        Ok(out)
    }
}

/// Rule 2: a visited macro, trait or trait impl of a package that dependent crate `dependent`
/// (and maybe others) uses.
fn opaque_item(items: &[&SymbolVersion], shown: &str, dependent: &str) -> Option<String> {
    items.iter().find_map(|sv| {
        let what = if sv.kind == "macro" || is_proc_macro_body(&sv.body) {
            "macro (its expansion sites"
        } else if matches!(sv.kind.as_str(), "trait" | "trait_alias") {
            "trait (calls of its methods"
        } else if sv.kind == "impl" && impl_type_names(&sv.display_name).len() == 2 {
            "trait impl (calls of its methods"
        } else {
            return None;
        };
        Some(format!(
            "visited `{}` of library package `{shown}` is a {what} in dependent crates such as \
             `{dependent}` are invisible to the graph)",
            sv.display_name
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_follow_cargo_target_layouts() {
        assert_eq!(rust_package("src/lib.rs"), Some(""));
        assert_eq!(rust_package("crates/x/src/a/b.rs"), Some("crates/x/"));
        assert_eq!(rust_package("crates/x/src/tests/t.rs"), Some("crates/x/"));
        assert_eq!(rust_package("crates/x/tests/it/main.rs"), Some("crates/x/"));
        assert_eq!(rust_package("crates/x/benches/b.rs"), Some("crates/x/"));
        assert_eq!(rust_package("crates/x/build.rs"), Some("crates/x/"));
        assert_eq!(rust_package("scripts/tool.rs"), None);
        assert_eq!(rust_src_package("src/lib.rs"), Some(""));
        assert_eq!(rust_src_package("crates/x/src/bin/m.rs"), Some("crates/x/"));
        assert_eq!(rust_src_package("crates/x/tests/t.rs"), None);
        assert!(non_library_target("crates/x/", "crates/x/src/bin/m.rs"));
        assert!(non_library_target("", "tests/it.rs"));
        assert!(non_library_target("", "build.rs"));
        assert!(!non_library_target("crates/x/", "crates/x/lib/root.rs"));
        assert!(!non_library_target("crates/x/", "crates/y/tests/t.rs"));
    }

    #[test]
    fn use_scanning_finds_glob_roots_and_path_words() {
        let text = "pub use ::lib_a::{prelude::*, x};\nuse super::*;\n// a user of `use`\n";
        let trees: Vec<&str> = use_statements(text).collect();
        assert_eq!(use_root(trees[0]), "lib_a");
        assert!(trees[0].contains('*'));
        assert_eq!(use_root(trees[1]), "super");
        assert_eq!(use_root(" {a::*}"), "");
        let words = path_words("gen::{scale, inner::Counter}(1)");
        assert_eq!(
            words.into_iter().collect::<Vec<_>>(),
            ["Counter", "gen", "inner", "scale"]
        );
        let ends: Vec<usize> = word_ends("lib_a::f(); my_lib_a::g()", "lib_a").collect();
        assert_eq!(ends, [5]);
        assert_eq!(path_span("a::b::c(1)"), "a::b::c");
    }

    #[test]
    fn method_calls_are_found_across_whitespace_and_line_breaks() {
        for text in [
            "s.bump()",
            "s\n    .bump()",
            "s.bump ()",
            "s.\n    bump\n    ()",
            "s . bump::<u8>()",
            "s.bump\n::<u8>\n()",
        ] {
            assert!(calls_method(text, "bump"), "{text:?}");
        }
        for text in [
            "bump()",
            "S::bump(&s)",
            "s.bumped()",
            "0..bump()",
            "s.bump_more()",
            "s.bump",
        ] {
            assert!(!calls_method(text, "bump"), "{text:?}");
        }
    }

    #[test]
    fn extern_crate_aliases_are_read() {
        assert_eq!(
            extern_crate_aliases(
                "extern crate lib_a as la;\nextern crate core;\npub extern  crate x as y ;"
            ),
            [("lib_a", "la"), ("x", "y")]
        );
    }
}
