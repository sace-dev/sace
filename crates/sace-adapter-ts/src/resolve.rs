mod cached;
mod files;
mod lookup;
mod semantic;
mod stable_links;

pub(crate) use cached::reconcile as reconcile_indexed_import;
pub(crate) use stable_links::preserve_import_links;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use oxc_resolver::ResolverGeneric;
use sace_engine::{CompatClass, PinnedSourceLookup};
use sace_host::{parallel_try_map, parallel_try_map_with_limit};
use sace_model::{
    ContainerId, Contract, DependencyEdge, EdgeKind, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};

use self::files::{GraphFiles, module_resolver};
use self::lookup::{ModulePathMemo, ResolvedModule, class_members, without_occurrence};
use self::semantic::interfaces::{self, MemberLookup, TypeHierarchy};
use self::semantic::{MemberAccess, Module, Request, Target, Usage, analyze_module};

pub(crate) fn is_disk_resolution_input(path: &Path) -> bool {
    GraphFiles::is_disk_resolution_input(path)
}

type Projection<'a> =
    dyn Fn(&Snapshot, &ContainerId) -> Result<ProjectedContainer, String> + Sync + 'a;

type ClassMembers<'a> = BTreeMap<&'a str, BTreeMap<&'a str, Vec<&'a SymbolVersion>>>;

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
    files: GraphFiles,
    root: PathBuf,
    module_paths: Option<ModulePathMemo>,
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
        Self::with_checkout_paths(
            snapshot,
            repo_root,
            configured_project,
            project,
            None,
            false,
        )
    }

    fn with_checkout_paths(
        snapshot: &'a Snapshot,
        repo_root: Option<&Path>,
        configured_project: Option<&Path>,
        project: &'a Projection<'a>,
        checkout_paths: Option<PinnedSourceLookup>,
        capture_inputs: bool,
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
        let files = GraphFiles::new(
            repo_root.map(|_| root.clone()),
            &known_files,
            configs,
            checkout_paths,
            capture_inputs,
        );
        let configured_project = configured_project.map(|path| root.join(path));
        let (value_resolver, type_resolver) = module_resolver(files.clone(), configured_project);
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
            files,
            root,
            module_paths: None,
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

    fn use_edges(
        &self,
        owner: &SymbolId,
        path: &Path,
        usage: &Usage,
        call_arities: Option<&BTreeSet<usize>>,
        edges: &mut BTreeSet<DependencyEdge>,
    ) -> Result<(), String> {
        // @sace-calls module_path
        // @sace-calls targets
        // @sace-calls symbol_targets
        // @sace-calls direct_member_targets
        let mut targets = BTreeSet::new();
        let mut is_external = false;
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
                is_external = has_external;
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
        let mut has_direct_target = false;
        for (to, direct) in targets {
            if direct {
                has_direct_target = true;
            }
            if &to != owner {
                let kind = if !direct && matches!(usage.kind, EdgeKind::Calls | EdgeKind::Extends) {
                    EdgeKind::References
                } else {
                    usage.kind.clone()
                };
                edges.insert(DependencyEdge { to, kind });
            }
        }
        if usage.kind == EdgeKind::Calls
            && !has_direct_target
            && !is_external
            && let Some(method) = usage.members.last()
            && let Some(arities) = call_arities
        {
            for &arity in arities {
                edges.insert(DependencyEdge::unresolved_member_call(method, arity));
            }
        }
        Ok(())
    }

    fn resolve_relation(
        &self,
        from: &Path,
        target: &Target,
        is_type: bool,
    ) -> Result<BTreeSet<SymbolId>, String> {
        match target {
            Target::Symbol(symbol) => Ok(BTreeSet::from([symbol.clone()])),
            Target::Import(Request { specifier, names }) => {
                let ResolvedModule::Graph(path) = self.module_path(from, specifier, is_type) else {
                    return Ok(BTreeSet::new());
                };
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
                let (resolved, _) = self.targets(None, path, names.clone(), &usage)?;
                Ok(resolved.into_iter().map(|(id, _)| id).collect())
            }
        }
    }

    fn prepared_hierarchy(&self, worker_limit: usize) -> Result<TypeHierarchy, String> {
        let Lookup::Prepared { modules, .. } = &self.lookup else {
            return Err("TypeScript import index was not prepared".into());
        };
        let relations: Vec<_> = modules
            .iter()
            .map(|(path, module)| (path.as_path(), module.as_ref()))
            .collect();
        let build = |relations: &[(&Path, &Module)]| {
            interfaces::build_hierarchy(self.snapshot, None, relations, &|path, target, is_type| {
                self.resolve_relation(path, target, is_type)
            })
        };
        if worker_limit <= 1 {
            return build(&relations);
        }
        let groups: Vec<_> = relations.chunks(64).collect();
        let mut hierarchy = TypeHierarchy::default();
        for group in
            parallel_try_map_with_limit(&groups, worker_limit, |relations| build(relations))?
        {
            hierarchy.extend(group);
        }
        Ok(hierarchy)
    }

    fn edges(&self, path: &Path, owner: &SymbolId) -> Result<BTreeSet<DependencyEdge>, String> {
        let mut edges = BTreeSet::new();
        if let Some(module) = self.module(path)? {
            let arity_map = module.usage_call_arities.get(owner);
            if let Some(uses) = module.uses.get(owner) {
                for usage in uses {
                    let arities = arity_map
                        .and_then(|map| map.get(&(usage.target.clone(), usage.members.clone())));
                    self.use_edges(owner, path, usage, arities, &mut edges)?;
                }
            }
            if let Some(unresolved_calls) = module.unresolved_member_calls.get(owner) {
                for (method, arity) in unresolved_calls {
                    edges.insert(DependencyEdge::unresolved_member_call(method, *arity));
                }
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
    index.hierarchy = index.prepared_hierarchy(1)?;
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

/// Reanalyze staged symbols with their whole modules and the same live export graph as import:
/// ONE graph index for all of them, ONE type hierarchy per container. Results are in input order.
pub(crate) fn symbol_edges(
    snapshot: &Snapshot,
    symbols: &[&SymbolVersion],
    repo_root: Option<&Path>,
    configured_project: Option<&Path>,
    project: &Projection<'_>,
) -> Vec<Result<BTreeSet<DependencyEdge>, String>> {
    let mut index = match Index::new(snapshot, repo_root, configured_project, project) {
        Ok(index) => index,
        Err(error) => return symbols.iter().map(|_| Err(error.clone())).collect(),
    };
    // @sace-calls enter_container
    let mut order: Vec<usize> = (0..symbols.len()).collect();
    order.sort_by_key(|&at| &symbols[at].container_id);
    let mut out: Vec<Result<BTreeSet<DependencyEdge>, String>> =
        symbols.iter().map(|_| Ok(BTreeSet::new())).collect();
    for group in order.chunk_by(|&a, &b| symbols[a].container_id == symbols[b].container_id) {
        let Some(&first) = group.first() else {
            continue;
        };
        let path = index.enter_container(&symbols[first].container_id);
        for &at in group {
            let edges = match &path {
                Ok(Some(path)) => index.edges(path, &symbols[at].symbol_id),
                Ok(None) => Ok(BTreeSet::new()),
                Err(error) => Err(error.clone()),
            };
            if let Some(slot) = out.get_mut(at) {
                *slot = edges;
            }
        }
    }
    out
}

impl Index<'_> {
    /// Point `hierarchy` at one container of the graph and return its path (`None` when the
    /// graph holds no TypeScript module there, so its symbols have no edges).
    fn enter_container(&mut self, container_id: &ContainerId) -> Result<Option<PathBuf>, String> {
        // @sace-calls module
        // @sace-calls module_path
        // @sace-calls targets
        let container = self
            .snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("TypeScript container {container_id} is missing"))?;
        let path = self.root.join(&container.path_meta);
        let Some(module) = self.module(&path)? else {
            return Ok(None);
        };
        if module.fatal_parse_error {
            return Err(format!(
                "Cannot analyze TypeScript module {}",
                container.path_meta
            ));
        }
        let containers = BTreeSet::from([container_id.as_str()]);
        let resolve_target = |from: &Path, target: &Target, is_type: bool| {
            let mut out = BTreeSet::new();
            match target {
                Target::Symbol(symbol) => {
                    out.insert(symbol.clone());
                }
                Target::Import(Request { specifier, names }) => {
                    if let ResolvedModule::Graph(next) = self.module_path(from, specifier, is_type)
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
                        let (resolved, _) = self.targets(None, next, names.clone(), &usage)?;
                        out.extend(resolved.into_iter().map(|(id, _)| id));
                    }
                }
            }
            Ok(out)
        };
        let hierarchy = interfaces::build_hierarchy(
            self.snapshot,
            Some(&containers),
            &[(path.as_path(), module.as_ref())],
            &resolve_target,
        )?;
        self.hierarchy = hierarchy;
        Ok(Some(path))
    }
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
                    .any(|edge| &edge.to == target && edge.kind.is_resolved())
        })
        .map(|(id, _)| id.clone())
        .collect()
}

pub(crate) mod prepared;
