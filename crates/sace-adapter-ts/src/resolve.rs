mod files;
mod semantic;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use oxc_resolver::ResolverGeneric;
use sace_engine::CompatClass;
use sace_host::parallel_try_map;
use sace_model::{
    ContainerId, Contract, DependencyEdge, EdgeKind, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};

use self::files::{GraphFiles, module_resolver};
use self::semantic::interfaces::{self, DispatchQuery, MemberLookup, TypeHierarchy};
use self::semantic::{MemberAccess, Module, Request, Target, Usage, analyze_module};

type Projection<'a> =
    dyn Fn(&Snapshot, &ContainerId) -> Result<ProjectedContainer, String> + Sync + 'a;

type ClassMembers<'a> = BTreeMap<&'a str, BTreeMap<&'a str, Vec<&'a SymbolVersion>>>;

fn without_occurrence(name: &str) -> &str {
    name.rsplit_once('#')
        .filter(|(_, suffix)| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
        .map_or(name, |(name, _)| name)
}

fn class_members<'a>(snapshot: &'a Snapshot, container: &str) -> ClassMembers<'a> {
    let mut members = ClassMembers::new();
    for symbol in snapshot.live_symbols_in_container(container) {
        let Some(parent) = symbol
            .parent_id
            .as_ref()
            .and_then(|id| snapshot.symbols.get(id))
            .filter(|parent| {
                parent.alive
                    && parent.container_id == container
                    && matches!(
                        parent.kind.as_str(),
                        "class" | "interface" | "const" | "let" | "var"
                    )
            })
        else {
            continue;
        };
        let name = without_occurrence(&symbol.display_name);
        let prefix = without_occurrence(&parent.display_name);
        let name = name
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('.'))
            .unwrap_or(name);
        members
            .entry(&parent.symbol_id)
            .or_default()
            .entry(name)
            .or_default()
            .push(symbol);
    }
    members
}

enum Lookup<'a> {
    Lazy {
        project: &'a Projection<'a>,
        members: Mutex<BTreeMap<&'a str, ClassMembers<'a>>>,
        modules: Mutex<BTreeMap<PathBuf, Arc<Module>>>,
    },
    Prepared {
        members: BTreeMap<&'a str, ClassMembers<'a>>,
        modules: BTreeMap<PathBuf, Arc<Module>>,
    },
}

struct Index<'a> {
    snapshot: &'a Snapshot,
    paths: BTreeMap<PathBuf, &'a ContainerId>,
    lookup: Lookup<'a>,
    hierarchy: TypeHierarchy,
    value_resolver: ResolverGeneric<GraphFiles>,
    type_resolver: ResolverGeneric<GraphFiles>,
    root: PathBuf,
}

#[cfg(windows)]
fn resolver_root(root: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::path::{Component, Prefix};

    // Oxc returns regular Windows paths even if the import root was canonicalized to
    // a verbatim path. Use the same spelling for the graph's file keys.
    let mut components = root.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return root;
    };
    let prefix = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => OsString::from(format!("{}:", char::from(drive))),
        Prefix::VerbatimUNC(server, share) => {
            let mut path = OsString::from(r"\\");
            path.push(server);
            path.push(r"\");
            path.push(share);
            path
        }
        _ => return root,
    };
    PathBuf::from(prefix).join(components.as_path())
}

impl<'a> Index<'a> {
    fn new(
        snapshot: &'a Snapshot,
        repo_root: Option<&Path>,
        configured_project: Option<&Path>,
        project: &'a Projection<'a>,
    ) -> Result<Self, String> {
        let root = std::path::absolute(repo_root.unwrap_or_else(|| Path::new(".")))
            .map_err(|error| format!("Cannot resolve TypeScript workspace root: {error}"))?;
        #[cfg(windows)]
        let root = resolver_root(root);
        let mut paths = BTreeMap::new();
        let mut known_files = BTreeSet::new();
        let mut configs = BTreeMap::new();
        for (id, container) in &snapshot.containers {
            let path = Path::new(&container.path_meta);
            known_files.insert(root.join(path));
            if container.language == crate::LANGUAGE {
                paths.insert(root.join(path), id);
            } else if path.extension().is_some_and(|ext| ext == "json")
                && let Ok(mut projected) = project(snapshot, id).or_else(|error| {
                    if container.language == sace_adapter_config::LANGUAGE {
                        sace_engine::LanguageAdapter::project_container(
                            &sace_adapter_config::ConfigAdapter::new(),
                            snapshot,
                            id,
                        )
                    } else {
                        Err(error)
                    }
                })
                && let Some(source) = projected.files.remove(&container.path_meta)
            {
                configs.insert(root.join(path), source);
            }
        }
        let files = GraphFiles::new(repo_root.map(|_| root.clone()), known_files, configs);
        let configured_project = configured_project.map(|path| root.join(path));
        let (value_resolver, type_resolver) = module_resolver(files, configured_project);
        Ok(Self {
            snapshot,
            paths,
            lookup: Lookup::Lazy {
                project,
                members: Mutex::default(),
                modules: Mutex::default(),
            },
            hierarchy: TypeHierarchy::default(),
            value_resolver,
            type_resolver,
            root,
        })
    }

    fn analyze(&self, id: &ContainerId, project: &Projection<'_>) -> Result<Module, String> {
        fn record_import_uses(
            snapshot: &Snapshot,
            id: &ContainerId,
            path_meta: &str,
            module: &mut Module,
        ) {
            let Ok(source_type) = oxc_span::SourceType::from_path(path_meta) else {
                return;
            };
            for symbol in snapshot.live_symbols_in_container(id) {
                if symbol.kind != "import" {
                    continue;
                }
                let allocator = oxc_allocator::Allocator::default();
                let parsed = oxc_parser::Parser::new(&allocator, &symbol.body, source_type).parse();
                if parsed.fatal_error {
                    continue;
                }
                for statement in &parsed.program.body {
                    let oxc_ast::ast::Statement::ImportDeclaration(import) = statement else {
                        continue;
                    };
                    let Some(specifiers) = &import.specifiers else {
                        continue;
                    };
                    let specifier_source = import.source.value.to_string();
                    let decl_is_type = import.import_kind.is_type();
                    for specifier in specifiers {
                        let (names, is_type) = match specifier {
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportSpecifier(spec) => (
                                vec![spec.imported.name().to_string()],
                                decl_is_type || spec.import_kind.is_type(),
                            ),
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(_) => {
                                (vec!["default".to_owned()], decl_is_type)
                            }
                            oxc_ast::ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(
                                _,
                            ) => continue,
                        };
                        let kind = if is_type {
                            EdgeKind::TypeRef
                        } else {
                            EdgeKind::References
                        };
                        module
                            .uses
                            .entry(symbol.symbol_id.clone())
                            .or_default()
                            .insert(Usage {
                                target: Target::Import(Request {
                                    specifier: specifier_source.clone(),
                                    names,
                                }),
                                kind,
                                members: Vec::new(),
                                access: MemberAccess::Static,
                            });
                    }
                }
            }
        }

        let path_meta = &self.snapshot.containers[id].path_meta;
        let mut projected = project(self.snapshot, id)?;
        let source = projected
            .files
            .remove(path_meta)
            .ok_or_else(|| format!("TypeScript projection is missing {path_meta}"))?;
        let maps = projected.maps.remove(path_meta).unwrap_or_default();
        let mut module = analyze_module(path_meta, &source, maps)?;
        if !module.fatal_parse_error {
            record_import_uses(self.snapshot, id, path_meta, &mut module);
        }
        Ok(module)
    }

    fn prepare(&mut self, prepared: Vec<(String, prepared::PreparedModule)>) -> Result<(), String> {
        prepared::install_prepared(self, prepared)
    }

    fn module(&self, path: &Path) -> Result<Option<Arc<Module>>, String> {
        match &self.lookup {
            Lookup::Prepared { modules, .. } => Ok(modules.get(path).cloned()),
            Lookup::Lazy {
                project, modules, ..
            } => {
                let mut modules = modules.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(module) = modules.get(path) {
                    return Ok(Some(Arc::clone(module)));
                }
                let Some(id) = self.paths.get(path) else {
                    return Ok(None);
                };
                let module = Arc::new(self.analyze(id, *project)?);
                modules.insert(path.to_path_buf(), Arc::clone(&module));
                Ok(Some(module))
            }
        }
    }

    fn module_path(&self, from: &Path, specifier: &str, is_type: bool) -> ResolvedModule {
        let resolver = if is_type {
            &self.type_resolver
        } else {
            &self.value_resolver
        };
        match resolver.resolve_file(from, specifier) {
            Ok(resolution) => {
                let path = resolution.into_path_buf();
                if self.paths.contains_key(&path) {
                    ResolvedModule::Graph(path)
                } else {
                    ResolvedModule::External
                }
            }
            Err(_)
                if specifier.starts_with("./")
                    || specifier.starts_with("../")
                    || specifier.starts_with('#') =>
            {
                ResolvedModule::Missing
            }
            Err(_) => ResolvedModule::External,
        }
    }

    fn targets(
        &self,
        owner: Option<&SymbolId>,
        path: PathBuf,
        names: Vec<String>,
        usage: &Usage,
    ) -> Result<(BTreeSet<(SymbolId, bool)>, bool), String> {
        let mut pending = vec![(path, names)];
        let mut seen = BTreeSet::new();
        let mut targets = BTreeSet::new();
        let mut has_external = false;
        while let Some((path, names)) = pending.pop() {
            if !seen.insert((path.clone(), names.clone())) {
                continue;
            }
            let Some(module) = self.module(&path)? else {
                continue;
            };
            let mut follow = |specifier: &str, names| match self.module_path(
                &path,
                specifier,
                matches!(usage.kind, EdgeKind::TypeRef | EdgeKind::Implements)
                    || usage.access == MemberAccess::Typed,
            ) {
                ResolvedModule::Graph(next) => pending.push((next, names)),
                ResolvedModule::External => has_external = true,
                ResolvedModule::Missing => {}
            };
            let Some((name, rest)) = names.split_first() else {
                for specifier in &module.stars {
                    follow(specifier, Vec::new());
                }
                pending.extend(
                    module
                        .exports
                        .keys()
                        .map(|key| (path.clone(), vec![key.clone()])),
                );
                continue;
            };
            match module.exports.get(name) {
                Some(Target::Symbol(symbol)) => {
                    self.symbol_targets(owner, symbol, rest, usage.access, &mut targets)?;
                }
                Some(Target::Import(import)) => {
                    let names = import.names.iter().chain(rest).cloned().collect();
                    follow(&import.specifier, names);
                }
                None if name != "default" => {
                    for specifier in &module.stars {
                        follow(specifier, names.clone());
                    }
                }
                None => {}
            }
        }
        Ok((targets, has_external))
    }

    /// Resolves a member target on `symbol`, walking its `extends` chain and interface dispatch.
    fn symbol_targets(
        &self,
        owner: Option<&SymbolId>,
        symbol: &SymbolId,
        names: &[String],
        access: MemberAccess,
        targets: &mut BTreeSet<(SymbolId, bool)>,
    ) -> Result<(), String> {
        const MAX_INHERITANCE_DEPTH: usize = 64;

        let Some((name, rest)) = names.split_first() else {
            targets.insert((symbol.clone(), true));
            return Ok(());
        };
        if access == MemberAccess::Static {
            targets.insert((symbol.clone(), false));
        }
        let found_direct =
            self.direct_member_targets(symbol, name, rest.is_empty(), access, targets);
        // ECMAScript private `#member` names are brand-scoped to the declaring class and never inherited.
        if name.starts_with('#') {
            return Ok(());
        }
        if !found_direct {
            let mut visited = BTreeSet::from([symbol.clone()]);
            let mut queue = std::collections::VecDeque::from([(symbol.clone(), 0usize)]);
            'walk: while let Some((current, depth)) = queue.pop_front() {
                if depth >= MAX_INHERITANCE_DEPTH {
                    continue;
                }
                for base in self.direct_superclasses(&current)? {
                    if !visited.insert(base.clone()) {
                        continue;
                    }
                    if self.direct_member_targets(&base, name, rest.is_empty(), access, targets) {
                        break 'walk;
                    }
                    queue.push_back((base, depth + 1));
                }
            }
        }
        if let Some(owner) = owner {
            let lookup = MemberLookup {
                lookup_member: &|sym, member_name, is_static| {
                    let acc = if is_static {
                        MemberAccess::StaticReceiver
                    } else {
                        MemberAccess::Instance
                    };
                    let mut found = BTreeSet::new();
                    self.direct_member_targets(sym, member_name, true, acc, &mut found);
                    found.into_iter().map(|(id, _)| id).collect()
                },
                load_interface_members: &|iface_id| {
                    let Some(sym) = self.snapshot.symbols.get(iface_id) else {
                        return Ok(BTreeSet::new());
                    };
                    let Some(c) = self.snapshot.containers.get(&sym.container_id) else {
                        return Ok(BTreeSet::new());
                    };
                    Ok(self
                        .module(&self.root.join(&c.path_meta))?
                        .and_then(|m| m.relations.interfaces.get(iface_id).cloned())
                        .map_or_else(BTreeSet::new, |info| info.members))
                },
            };
            interfaces::dispatch_member_targets(
                &self.hierarchy,
                self.snapshot,
                &lookup,
                DispatchQuery {
                    owner,
                    target: symbol,
                    name,
                    direct: rest.is_empty(),
                    access,
                },
                targets,
            )?;
        }
        Ok(())
    }

    fn direct_member_targets(
        &self,
        symbol: &SymbolId,
        name: &str,
        direct: bool,
        access: MemberAccess,
        targets: &mut BTreeSet<(SymbolId, bool)>,
    ) -> bool {
        let Some(parent) = self.snapshot.symbols.get(symbol) else {
            return false;
        };
        match &self.lookup {
            Lookup::Prepared { members, .. } => members
                .get(parent.container_id.as_str())
                .is_some_and(|members| {
                    Self::member_targets(members, symbol, name, direct, access, targets)
                }),
            Lookup::Lazy { members, .. } => {
                let mut members = members.lock().unwrap_or_else(PoisonError::into_inner);
                let members = members
                    .entry(&parent.container_id)
                    .or_insert_with(|| class_members(self.snapshot, &parent.container_id));
                Self::member_targets(members, symbol, name, direct, access, targets)
            }
        }
    }

    fn resolve_export_symbols(
        &self,
        path: PathBuf,
        names: Vec<String>,
        out: &mut Vec<SymbolId>,
    ) -> Result<(), String> {
        let mut pending = vec![(path, names)];
        let mut seen = BTreeSet::new();
        while let Some((path, names)) = pending.pop() {
            if !seen.insert((path.clone(), names.clone())) {
                continue;
            }
            let Some(module) = self.module(&path)? else {
                continue;
            };
            let Some((name, rest)) = names.split_first() else {
                continue;
            };
            match module.exports.get(name) {
                Some(Target::Symbol(symbol)) => {
                    if rest.is_empty() {
                        out.push(symbol.clone());
                    } else if let Some((member, tail)) = rest.split_first() {
                        let mut resolved = BTreeSet::new();
                        self.direct_member_targets(
                            symbol,
                            member,
                            tail.is_empty(),
                            MemberAccess::Static,
                            &mut resolved,
                        );
                        for (id, direct) in resolved {
                            if direct {
                                out.push(id);
                            }
                        }
                    }
                }
                Some(Target::Import(import)) => {
                    let next_names = import.names.iter().chain(rest).cloned().collect();
                    let resolved = match self.module_path(&path, &import.specifier, false) {
                        ResolvedModule::Missing => self.module_path(&path, &import.specifier, true),
                        other => other,
                    };
                    if let ResolvedModule::Graph(next) = resolved {
                        pending.push((next, next_names));
                    }
                }
                None if name != "default" => {
                    for specifier in &module.stars {
                        let resolved = match self.module_path(&path, specifier, false) {
                            ResolvedModule::Missing => self.module_path(&path, specifier, true),
                            other => other,
                        };
                        if let ResolvedModule::Graph(next) = resolved {
                            pending.push((next, names.clone()));
                        }
                    }
                }
                None => {}
            }
        }
        Ok(())
    }

    fn direct_superclasses(&self, symbol: &SymbolId) -> Result<Vec<SymbolId>, String> {
        let Some(sym) = self.snapshot.symbols.get(symbol) else {
            return Ok(Vec::new());
        };
        if !sym.alive || !matches!(sym.kind.as_str(), "class" | "const" | "let" | "var") {
            return Ok(Vec::new());
        }
        let Some(container) = self.snapshot.containers.get(&sym.container_id) else {
            return Ok(Vec::new());
        };
        let path = self.root.join(&container.path_meta);
        let Some(module) = self.module(&path)? else {
            return Ok(Vec::new());
        };
        let Some(uses) = module.uses.get(symbol) else {
            return Ok(Vec::new());
        };
        let mut bases = Vec::new();
        for usage in uses {
            if usage.kind != EdgeKind::Extends {
                continue;
            }
            match &usage.target {
                Target::Symbol(base) => {
                    if usage.members.is_empty() {
                        bases.push(base.clone());
                    } else if let Some((first, rest)) = usage.members.split_first() {
                        let mut resolved = BTreeSet::new();
                        self.direct_member_targets(
                            base,
                            first,
                            rest.is_empty(),
                            MemberAccess::Static,
                            &mut resolved,
                        );
                        for (id, direct) in resolved {
                            if direct {
                                bases.push(id);
                            }
                        }
                    }
                }
                Target::Import(Request { specifier, names }) => {
                    let full_names: Vec<_> = names.iter().chain(&usage.members).cloned().collect();
                    let resolved = match self.module_path(&path, specifier, false) {
                        ResolvedModule::Missing => self.module_path(&path, specifier, true),
                        other => other,
                    };
                    if let ResolvedModule::Graph(next) = resolved {
                        self.resolve_export_symbols(next, full_names, &mut bases)?;
                    }
                }
            }
        }
        Ok(bases)
    }

    fn member_targets(
        members: &ClassMembers<'_>,
        symbol: &SymbolId,
        name: &str,
        direct: bool,
        access: MemberAccess,
        targets: &mut BTreeSet<(SymbolId, bool)>,
    ) -> bool {
        let Some(children) = members
            .get(symbol.as_str())
            .and_then(|members| members.get(name))
        else {
            return false;
        };
        let is_static = matches!(access, MemberAccess::Static | MemberAccess::StaticReceiver);
        let mut matched = false;
        for child in children {
            // Extracted method contracts preserve the static modifier, including for accessors.
            if child.kind != "method"
                || child.contract.surface.starts_with("method static ") == is_static
            {
                targets.insert((child.symbol_id.clone(), direct));
                matched = true;
            }
        }
        matched
    }

    fn use_edges(
        &self,
        owner: &SymbolId,
        path: &Path,
        usage: &Usage,
        edges: &mut BTreeSet<DependencyEdge>,
    ) -> Result<(), String> {
        let mut targets = BTreeSet::new();
        match &usage.target {
            Target::Symbol(symbol) => {
                self.symbol_targets(
                    Some(owner),
                    symbol,
                    &usage.members,
                    usage.access,
                    &mut targets,
                )?;
            }
            Target::Import(Request { specifier, names }) => {
                let names: Vec<_> = names.iter().chain(&usage.members).cloned().collect();
                let is_type = matches!(usage.kind, EdgeKind::TypeRef | EdgeKind::Implements)
                    || usage.access == MemberAccess::Typed;
                let (resolved, has_external) = match self.module_path(path, specifier, is_type) {
                    ResolvedModule::Graph(next) => {
                        self.targets(Some(owner), next, names.clone(), usage)?
                    }
                    ResolvedModule::External => return Ok(()),
                    ResolvedModule::Missing => (BTreeSet::new(), false),
                };
                if resolved.is_empty()
                    && !has_external
                    && !names.is_empty()
                    && usage.access == MemberAccess::Static
                {
                    let name = names.first().map_or("*", String::as_str);
                    edges.insert(DependencyEdge {
                        to: format!("{specifier}#{name}"),
                        kind: EdgeKind::Unresolved,
                    });
                }
                targets = resolved;
            }
        }
        for (to, direct) in targets {
            if &to != owner {
                let kind = if !direct && matches!(usage.kind, EdgeKind::Calls | EdgeKind::Extends) {
                    EdgeKind::References
                } else {
                    usage.kind.clone()
                };
                edges.insert(DependencyEdge { to, kind });
            }
        }
        Ok(())
    }

    fn edges(&self, path: &Path, owner: &SymbolId) -> Result<BTreeSet<DependencyEdge>, String> {
        let mut edges = BTreeSet::new();
        if let Some(module) = self.module(path)?
            && let Some(uses) = module.uses.get(owner)
        {
            for usage in uses {
                self.use_edges(owner, path, usage, &mut edges)?;
            }
        }
        let lookup = MemberLookup {
            lookup_member: &|sym, member_name, is_static| {
                let acc = if is_static {
                    MemberAccess::StaticReceiver
                } else {
                    MemberAccess::Instance
                };
                let mut found = BTreeSet::new();
                self.direct_member_targets(sym, member_name, true, acc, &mut found);
                found.into_iter().map(|(id, _)| id).collect()
            },
            load_interface_members: &|iface_id| {
                let Some(sym) = self.snapshot.symbols.get(iface_id) else {
                    return Ok(BTreeSet::new());
                };
                let Some(c) = self.snapshot.containers.get(&sym.container_id) else {
                    return Ok(BTreeSet::new());
                };
                Ok(self
                    .module(&self.root.join(&c.path_meta))?
                    .and_then(|m| m.relations.interfaces.get(iface_id).cloned())
                    .map_or_else(BTreeSet::new, |info| info.members))
            },
        };
        interfaces::extra_symbol_edges(&self.hierarchy, self.snapshot, &lookup, owner, &mut edges)?;
        Ok(edges)
    }
}

/// Link semantic references after extraction has assigned IDs to every source declaration.
pub(crate) fn link_snapshot(
    snapshot: &mut Snapshot,
    repo_root: Option<&Path>,
    configured_project: Option<&Path>,
    project: &Projection<'_>,
) -> Result<(), String> {
    let mut index = Index::new(snapshot, repo_root, configured_project, project)?;
    let paths: Vec<PathBuf> = index.paths.keys().cloned().collect();
    let mut loaded = Vec::with_capacity(paths.len());
    for path in paths {
        if let Some(module) = index.module(&path)? {
            loaded.push((path, module));
        }
    }
    index.hierarchy = {
        let refs: Vec<(&Path, &Module)> = loaded
            .iter()
            .map(|(p, m)| (p.as_path(), m.as_ref()))
            .collect();
        let resolve_target = |from: &Path, target: &Target, is_type: bool| {
            let mut out = BTreeSet::new();
            match target {
                Target::Symbol(symbol) => {
                    out.insert(symbol.clone());
                }
                Target::Import(Request { specifier, names }) => {
                    if let ResolvedModule::Graph(next) = index.module_path(from, specifier, is_type)
                    {
                        let usage = Usage {
                            members: Vec::new(),
                            access: if is_type {
                                MemberAccess::Typed
                            } else {
                                MemberAccess::Static
                            },
                            target: target.clone(),
                            kind: if is_type {
                                EdgeKind::TypeRef
                            } else {
                                EdgeKind::References
                            },
                        };
                        let (resolved, _) = index.targets(None, next, names.clone(), &usage)?;
                        out.extend(resolved.into_iter().map(|(id, _)| id));
                    }
                }
            }
            Ok(out)
        };
        interfaces::build_hierarchy(index.snapshot, None, &refs, &resolve_target)?
    };
    let edges = import_edges(&index, snapshot)?;
    apply_import_edges(snapshot, edges);
    Ok(())
}

/// Link semantic edges for a freshly imported snapshot using pre-analyzed modules.
#[expect(clippy::disallowed_methods, reason = "opt-in import benchmark timings")]
pub(crate) fn link_import(
    snapshot: &mut Snapshot,
    root: &Path,
    configured_project: Option<&Path>,
    prepared: Vec<(String, prepared::PreparedModule)>,
    timings: bool,
) -> Result<(Duration, Duration), String> {
    let analyze_start = timings.then(Instant::now);
    let project = &crate::project::project;
    let mut index = Index::new(snapshot, Some(root), configured_project, project)?;
    index.prepare(prepared)?;
    index.hierarchy = if let Lookup::Prepared { modules, .. } = &index.lookup {
        let refs: Vec<(&Path, &Module)> = modules
            .iter()
            .map(|(p, m)| (p.as_path(), m.as_ref()))
            .collect();
        let resolve_target = |from: &Path, target: &Target, is_type: bool| {
            let mut out = BTreeSet::new();
            match target {
                Target::Symbol(symbol) => {
                    out.insert(symbol.clone());
                }
                Target::Import(Request { specifier, names }) => {
                    if let ResolvedModule::Graph(next) = index.module_path(from, specifier, is_type)
                    {
                        let usage = Usage {
                            members: Vec::new(),
                            access: if is_type {
                                MemberAccess::Typed
                            } else {
                                MemberAccess::Static
                            },
                            target: target.clone(),
                            kind: if is_type {
                                EdgeKind::TypeRef
                            } else {
                                EdgeKind::References
                            },
                        };
                        let (resolved, _) = index.targets(None, next, names.clone(), &usage)?;
                        out.extend(resolved.into_iter().map(|(id, _)| id));
                    }
                }
            }
            Ok(out)
        };
        interfaces::build_hierarchy(index.snapshot, None, &refs, &resolve_target)?
    } else {
        return Err("TypeScript import index was not prepared".into());
    };
    let analyze = analyze_start.map_or(Duration::ZERO, |start| start.elapsed());

    let link_start = timings.then(Instant::now);
    let Lookup::Prepared { modules, .. } = &index.lookup else {
        return Err("TypeScript import index was not prepared".into());
    };
    let modules: Vec<_> = modules.iter().collect();
    let batches = parallel_try_map(&modules, |&(path, _)| {
        let Some(&expected_container) = index.paths.get(path) else {
            return Ok(Vec::new());
        };
        let mut linked = Vec::new();
        for symbol in snapshot.live_symbols_in_container(expected_container) {
            if symbol.language != crate::LANGUAGE {
                continue;
            }
            let edges = index.edges(path, &symbol.symbol_id)?;
            if !edges.is_empty() {
                linked.push((symbol.symbol_id.clone(), edges));
            }
        }
        Ok::<_, String>(linked)
    })?;
    drop(index);
    for batch in batches {
        for (id, refs) in batch {
            if let Some(symbol) = snapshot.symbols.get_mut(&id) {
                symbol.refs = refs;
            }
        }
    }
    Ok((
        analyze,
        link_start.map_or(Duration::ZERO, |start| start.elapsed()),
    ))
}

pub(crate) fn link_partial(
    context: &Snapshot,
    partial: &mut Snapshot,
    repo_root: Option<&Path>,
    configured_project: Option<&Path>,
    project: &Projection<'_>,
) -> Result<(), String> {
    let mut view = context.clone();
    let replaced_paths: BTreeSet<&str> = partial
        .containers
        .values()
        .map(|container| container.path_meta.as_str())
        .collect();
    view.containers.retain(|id, container| {
        !partial.containers.contains_key(id)
            && !replaced_paths.contains(container.path_meta.as_str())
    });
    view.symbols
        .retain(|_, symbol| view.containers.contains_key(&symbol.container_id));
    view.containers.extend(partial.containers.clone());
    view.symbols.extend(partial.symbols.clone());

    let mut index = Index::new(&view, repo_root, configured_project, project)?;
    let partial_containers: BTreeSet<&str> =
        partial.containers.keys().map(String::as_str).collect();
    let paths: Vec<PathBuf> = index
        .paths
        .iter()
        .filter(|(_, cid)| partial_containers.contains(cid.as_str()))
        .map(|(p, _)| p.clone())
        .collect();
    let mut loaded = Vec::with_capacity(paths.len());
    for path in paths {
        if let Some(module) = index.module(&path)? {
            loaded.push((path, module));
        }
    }
    index.hierarchy = {
        let refs: Vec<(&Path, &Module)> = loaded
            .iter()
            .map(|(p, m)| (p.as_path(), m.as_ref()))
            .collect();
        let resolve_target = |from: &Path, target: &Target, is_type: bool| {
            let mut out = BTreeSet::new();
            match target {
                Target::Symbol(symbol) => {
                    out.insert(symbol.clone());
                }
                Target::Import(Request { specifier, names }) => {
                    if let ResolvedModule::Graph(next) = index.module_path(from, specifier, is_type)
                    {
                        let usage = Usage {
                            members: Vec::new(),
                            access: if is_type {
                                MemberAccess::Typed
                            } else {
                                MemberAccess::Static
                            },
                            target: target.clone(),
                            kind: if is_type {
                                EdgeKind::TypeRef
                            } else {
                                EdgeKind::References
                            },
                        };
                        let (resolved, _) = index.targets(None, next, names.clone(), &usage)?;
                        out.extend(resolved.into_iter().map(|(id, _)| id));
                    }
                }
            }
            Ok(out)
        };
        interfaces::build_hierarchy(
            index.snapshot,
            Some(&partial_containers),
            &refs,
            &resolve_target,
        )?
    };
    let edges = import_edges(&index, partial)?;
    apply_import_edges(partial, edges);
    Ok(())
}

fn import_edges(
    index: &Index<'_>,
    owners: &Snapshot,
) -> Result<BTreeMap<SymbolId, BTreeSet<DependencyEdge>>, String> {
    let mut edges = BTreeMap::new();
    for (id, symbol) in owners
        .live_symbols()
        .filter(|(_, symbol)| symbol.language == crate::LANGUAGE)
    {
        if let Some(container) = owners.containers.get(&symbol.container_id) {
            let linked = index.edges(&index.root.join(&container.path_meta), id)?;
            edges.insert(id.clone(), linked);
        }
    }
    Ok(edges)
}

fn apply_import_edges(
    snapshot: &mut Snapshot,
    edges: BTreeMap<SymbolId, BTreeSet<DependencyEdge>>,
) {
    for (id, refs) in edges {
        if let Some(symbol) = snapshot.symbols.get_mut(&id) {
            symbol.refs = refs;
        }
    }
}

/// Reanalyze one staged symbol with its whole module and the same live export graph as import.
pub(crate) fn symbol_edges(
    snapshot: &Snapshot,
    symbol: &SymbolVersion,
    repo_root: Option<&Path>,
    configured_project: Option<&Path>,
    project: &Projection<'_>,
) -> Result<BTreeSet<DependencyEdge>, String> {
    let container = snapshot
        .containers
        .get(&symbol.container_id)
        .ok_or_else(|| format!("TypeScript container {} is missing", symbol.container_id))?;
    let mut index = Index::new(snapshot, repo_root, configured_project, project)?;
    let path = index.root.join(&container.path_meta);
    let Some(module) = index.module(&path)? else {
        return Ok(BTreeSet::new());
    };
    if module.fatal_parse_error {
        return Err(format!(
            "Cannot analyze TypeScript module {}",
            container.path_meta
        ));
    }
    let containers = BTreeSet::from([symbol.container_id.as_str()]);
    index.hierarchy = {
        let resolve_target = |from: &Path, target: &Target, is_type: bool| {
            let mut out = BTreeSet::new();
            match target {
                Target::Symbol(symbol) => {
                    out.insert(symbol.clone());
                }
                Target::Import(Request { specifier, names }) => {
                    if let ResolvedModule::Graph(next) = index.module_path(from, specifier, is_type)
                    {
                        let usage = Usage {
                            members: Vec::new(),
                            access: if is_type {
                                MemberAccess::Typed
                            } else {
                                MemberAccess::Static
                            },
                            target: target.clone(),
                            kind: if is_type {
                                EdgeKind::TypeRef
                            } else {
                                EdgeKind::References
                            },
                        };
                        let (resolved, _) = index.targets(None, next, names.clone(), &usage)?;
                        out.extend(resolved.into_iter().map(|(id, _)| id));
                    }
                }
            }
            Ok(out)
        };
        interfaces::build_hierarchy(
            index.snapshot,
            Some(&containers),
            &[(path.as_path(), module.as_ref())],
            &resolve_target,
        )?
    };
    index.edges(&path, &symbol.symbol_id)
}

/// Match the sidecar's conservative contract comparison until TS assignability is available.
pub(crate) fn classify_compat(old: &Contract, new: &Contract) -> CompatClass {
    if old.contract_hash == new.contract_hash {
        CompatClass::Identical
    } else {
        CompatClass::Breaking
    }
}

/// Direct dependents and structural children whose validity depends on the target.
pub(crate) fn impacted(snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
    snapshot
        .live_symbols()
        .filter(|(_, symbol)| {
            symbol.parent_id.as_ref() == Some(target)
                || symbol
                    .refs
                    .iter()
                    .any(|edge| &edge.to == target && edge.kind != EdgeKind::Unresolved)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

enum ResolvedModule {
    Graph(PathBuf),
    External,
    Missing,
}

pub(crate) mod prepared;
