use crate::{
    LANGUAGE,
    extract::{declarations, parse, parse_body},
    project,
    scope::Uses,
};
use ruff_python_ast::{Expr, Identifier, Stmt, StmtImportFrom};
use sace_model::{
    Container, DepOrderEntry, DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn base_name(name: &str) -> &str {
    name.split_once('#').map_or(name, |(name, _)| name)
}

#[derive(Debug, Clone)]
enum Binding<'a> {
    Symbol(&'a SymbolVersion),
    Module(String),
    External,
}

#[derive(Debug, Default)]
struct Module<'a> {
    bindings: BTreeMap<String, (Binding<'a>, Option<&'a str>)>,
    dependencies: Vec<DepOrderEntry>,
    import_refs: BTreeMap<&'a str, BTreeSet<DependencyEdge>>,
}

#[derive(Debug)]
pub(crate) struct Index<'a> {
    snapshot: &'a Snapshot,
    modules: BTreeMap<String, &'a Container>,
    packages: BTreeMap<&'a str, Vec<String>>,
    scopes: BTreeMap<&'a str, Module<'a>>,
    exports: BTreeMap<(&'a str, &'a str), &'a SymbolVersion>,
    methods: BTreeMap<(&'a str, &'a str), &'a SymbolVersion>,
}

impl<'a> Index<'a> {
    /// Indexes `snapshot`'s Python modules under the `pyproject.toml` source roots it carries as
    /// config containers plus `extra_roots` (read from disk by a standalone import).
    pub(crate) fn new(
        snapshot: &'a Snapshot,
        extra_roots: &BTreeSet<crate::roots::SourceRoot>,
    ) -> Self {
        let mut index = Self {
            snapshot,
            modules: BTreeMap::new(),
            packages: BTreeMap::new(),
            scopes: BTreeMap::new(),
            exports: BTreeMap::new(),
            methods: BTreeMap::new(),
        };
        let by_path: BTreeMap<_, _> = snapshot
            .containers
            .values()
            .filter(|container| container.language == LANGUAGE)
            .map(|container| (container.path_meta.as_str(), container))
            .collect();
        let mut roots = crate::roots::from_snapshot(snapshot);
        roots.extend(extra_roots.iter().cloned());
        let mut module_names = Vec::new();
        for (&path, &container) in &by_path {
            let mut repo_parts: Vec<_> = path.split('/').map(ToOwned::to_owned).collect();
            let Some(file) = repo_parts.pop() else {
                continue;
            };
            let name = file
                .strip_suffix(".py")
                .or_else(|| file.strip_suffix(".pyi"))
                .unwrap_or(&file);
            let mut package_start = repo_parts.len();
            for depth in (1..=repo_parts.len()).rev() {
                let init = format!("{}/__init__.py", repo_parts[..depth].join("/"));
                if by_path.contains_key(init.as_str())
                    || by_path.contains_key(format!("{init}i").as_str())
                {
                    package_start = depth - 1;
                } else {
                    break;
                }
            }
            let packages = repo_parts[package_start..].to_vec();
            let mut primary = packages.clone();
            if name != "__init__" {
                primary.push(name.to_string());
                repo_parts.push(name.to_string());
            }
            index
                .packages
                .insert(container.container_id.as_str(), packages);
            if !primary.is_empty() {
                module_names.push((primary.join("."), container));
            }
            if !repo_parts.is_empty() {
                module_names.push((repo_parts.join("."), container));
                if let Some(src) = repo_parts.iter().rposition(|part| part == "src")
                    && src + 1 < repo_parts.len()
                {
                    module_names.push((repo_parts[src + 1..].join("."), container));
                }
            }
            module_names.extend(
                roots
                    .iter()
                    .filter_map(|root| crate::roots::module_name(root, &repo_parts))
                    .map(|name| (name, container)),
            );
            for symbol in project::members(snapshot, container) {
                let name = base_name(&symbol.display_name);
                if let Some(parent) = &symbol.parent_id {
                    index.methods.insert((parent, name), symbol);
                } else if is_named(symbol) {
                    index
                        .exports
                        .insert((&container.container_id, name), symbol);
                }
            }
        }
        let mut ambiguous = BTreeSet::new();
        for (name, container) in module_names {
            if ambiguous.contains(&name) {
                continue;
            }
            if let Some(existing) = index.modules.get(&name) {
                let stem = |container: &Container| {
                    container
                        .path_meta
                        .rsplit_once('.')
                        .map(|(stem, _)| stem.to_owned())
                };
                // A source module and its adjacent stub are two views of the same module.
                if stem(existing) != stem(container) {
                    index.modules.remove(&name);
                    ambiguous.insert(name);
                }
            } else {
                index.modules.insert(name, container);
            }
        }
        for container in by_path.values() {
            let scope = index.module_scope(container, &by_path);
            index.scopes.insert(&container.container_id, scope);
        }
        index
    }

    fn module_scope(
        &self,
        container: &'a Container,
        by_path: &BTreeMap<&str, &'a Container>,
    ) -> Module<'a> {
        let mut scope = Module::default();
        let id = container.container_id.as_str();
        let parts: Vec<_> = container.path_meta.split('/').collect();
        for depth in 1..parts.len() {
            let init = format!("{}/__init__.py", parts[..depth].join("/"));
            if let Some(package) = by_path
                .get(init.as_str())
                .or_else(|| by_path.get(format!("{init}i").as_str()))
            {
                scope.dependency(id, package, true);
            }
        }
        for header in &container.external_imports {
            self.bind_imports(&mut scope, id, header, None);
        }
        for symbol in project::members(self.snapshot, container) {
            if symbol.parent_id.is_some() {
                continue;
            }
            if symbol.kind == "import" {
                self.bind_imports(&mut scope, id, &symbol.body, Some(&symbol.symbol_id));
            } else if is_named(symbol) {
                scope.bindings.insert(
                    base_name(&symbol.display_name).to_string(),
                    (Binding::Symbol(symbol), None),
                );
            }
        }
        scope
    }

    fn bind_imports(&self, scope: &mut Module<'a>, id: &str, body: &str, binder: Option<&'a str>) {
        let Some(parsed) = parse(body) else { return };
        for statement in &parsed.syntax().body {
            self.bind_statement(scope, id, statement, binder);
        }
    }

    fn bind_statement(
        &self,
        scope: &mut Module<'a>,
        id: &str,
        statement: &Stmt,
        binder: Option<&'a str>,
    ) {
        match statement {
            Stmt::Import(import) => {
                for alias in &import.names {
                    let full = alias.name.as_str();
                    for (end, _) in full
                        .match_indices('.')
                        .chain(std::iter::once((full.len(), "")))
                    {
                        if let Some(module) =
                            full.get(..end).and_then(|prefix| self.modules.get(prefix))
                        {
                            scope.dependency(id, module, false);
                        }
                    }
                    let root = full.split('.').next().unwrap_or(full);
                    let binding = alias
                        .asname
                        .as_ref()
                        .map_or((root, root), |name| (name.as_str(), full));
                    scope.bindings.insert(
                        binding.0.into(),
                        (Binding::Module(binding.1.into()), binder),
                    );
                }
            }
            Stmt::ImportFrom(import) => self.bind_from(scope, id, import, binder),
            _ => {}
        }
    }

    fn bind_from(
        &self,
        scope: &mut Module<'a>,
        id: &str,
        import: &StmtImportFrom,
        binder: Option<&'a str>,
    ) {
        let Some(base) = self.import_base(id, import) else {
            return;
        };
        let module = self.modules.get(&base);
        if let Some(module) = module {
            scope.dependency(id, module, false);
        }
        for alias in &import.names {
            let name = alias.name.as_str();
            if name == "*" {
                if let Some(module) = module {
                    self.bind_star(scope, module, binder);
                }
                continue;
            }
            let binding = if let Some(symbol) = module.and_then(|module| self.export(module, name))
            {
                if let Some(binder) = binder {
                    scope
                        .import_refs
                        .entry(binder)
                        .or_default()
                        .insert(DependencyEdge {
                            to: symbol.symbol_id.clone(),
                            kind: EdgeKind::References,
                        });
                }
                Binding::Symbol(symbol)
            } else {
                let dotted = format!("{base}.{name}");
                if let Some(module) = self.modules.get(&dotted) {
                    scope.dependency(id, module, false);
                    Binding::Module(dotted)
                } else {
                    Binding::External
                }
            };
            let bound = alias.asname.as_ref().map_or(name, Identifier::as_str);
            scope.bindings.insert(bound.to_string(), (binding, binder));
        }
    }

    fn bind_star(&self, scope: &mut Module<'a>, module: &Container, binder: Option<&'a str>) {
        let explicit = self
            .export(module, "__all__")
            .and_then(|symbol| static_exports(&symbol.body));
        for symbol in project::members(self.snapshot, module) {
            let name = base_name(&symbol.display_name);
            if symbol.parent_id.is_none()
                && is_named(symbol)
                && explicit
                    .as_ref()
                    .map_or_else(|| !name.starts_with('_'), |names| names.contains(name))
            {
                scope
                    .bindings
                    .insert(name.into(), (Binding::Symbol(symbol), binder));
            }
        }
    }

    fn import_base(&self, id: &str, import: &StmtImportFrom) -> Option<String> {
        let name = import.module.as_ref().map(Identifier::as_str);
        if import.level == 0 {
            return name.map(ToOwned::to_owned);
        }
        let package = self.packages.get(id)?;
        let parents = usize::try_from(import.level - 1).ok()?;
        let count = package.len().checked_sub(parents)?;
        if count == 0 {
            return None;
        }
        let mut base = package.get(..count)?.join(".");
        if let Some(name) = name {
            base.push('.');
            base.push_str(name);
        }
        Some(base)
    }

    fn export(&self, module: &Container, name: &str) -> Option<&'a SymbolVersion> {
        self.exports
            .get(&(module.container_id.as_str(), name))
            .copied()
    }

    fn resolve(
        &self,
        binding: &Binding<'a>,
        attributes: &[&str],
    ) -> Option<(&'a SymbolVersion, bool)> {
        match binding {
            Binding::Symbol(symbol) => {
                if let Some(first) = attributes.first()
                    && let Some(method) = self.methods.get(&(symbol.symbol_id.as_str(), *first))
                {
                    return Some((method, attributes.len() == 1));
                }
                Some((symbol, attributes.is_empty()))
            }
            Binding::Module(module) => {
                let mut dotted = module.clone();
                let mut result = None;
                for (position, attribute) in attributes.iter().enumerate() {
                    if let Some(symbol) = self
                        .modules
                        .get(&dotted)
                        .and_then(|container| self.export(container, attribute))
                    {
                        if let Some(next) = attributes.get(position + 1)
                            && let Some(method) =
                                self.methods.get(&(symbol.symbol_id.as_str(), *next))
                        {
                            result = Some((*method, position + 2 == attributes.len()));
                        } else {
                            result = Some((symbol, position + 1 == attributes.len()));
                        }
                    }
                    dotted.push('.');
                    dotted.push_str(attribute);
                }
                result
            }
            Binding::External => None,
        }
    }

    fn single_base(&self, class: &SymbolVersion) -> Option<&'a SymbolVersion> {
        let (_, parsed, offset) = parse_body(&class.body)?;
        let [Stmt::ClassDef(class_def)] = declarations(parsed.syntax(), offset) else {
            return None;
        };
        let [base] = class_def.arguments.as_ref()?.args.as_ref() else {
            return None;
        };
        let mut base = base;
        let mut attributes = Vec::new();
        while let Expr::Attribute(attribute) = base {
            attributes.push(attribute.attr.as_str());
            base = &attribute.value;
        }
        let Expr::Name(name) = base else {
            return None;
        };
        attributes.reverse();
        let scope = self.scopes.get(class.container_id.as_str())?;
        let (binding, _) = scope.bindings.get(name.id.as_str())?;
        let (symbol, exact) = self.resolve(binding, &attributes)?;
        (exact && symbol.kind == "class").then_some(symbol)
    }

    fn super_method(&self, owner: &SymbolVersion, name: &str) -> Option<&'a SymbolVersion> {
        let mut class = self.snapshot.symbols.get(owner.parent_id.as_ref()?)?;
        let mut seen = BTreeSet::new();
        while seen.insert(class.symbol_id.as_str()) {
            class = self.single_base(class)?;
            if let Some(method) = self.methods.get(&(class.symbol_id.as_str(), name)) {
                return Some(method);
            }
        }
        None
    }

    pub(crate) fn refs(&self, symbol: &SymbolVersion, body: &[Stmt]) -> BTreeSet<DependencyEdge> {
        let mut refs = BTreeSet::new();
        let Some(scope) = self.scopes.get(symbol.container_id.as_str()) else {
            return refs;
        };
        if let Some(imports) = scope.import_refs.get(symbol.symbol_id.as_str()) {
            refs.extend(imports.iter().cloned());
        }
        if let Some(parent) = &symbol.parent_id {
            refs.insert(DependencyEdge {
                to: parent.clone(),
                kind: EdgeKind::ChildOf,
            });
        }
        let uses = Uses::of(body, symbol.parent_id.is_some());
        for access in uses.accesses {
            let target = if access.super_receiver {
                if scope.bindings.contains_key("super") {
                    None
                } else {
                    access
                        .attributes
                        .first()
                        .and_then(|name| self.super_method(symbol, name))
                        .map(|method| (method, access.attributes.len() == 1))
                }
            } else if access.receiver {
                symbol
                    .parent_id
                    .as_deref()
                    .and_then(|parent| self.methods.get(&(parent, *access.attributes.first()?)))
                    .map(|method| (*method, access.attributes.len() == 1))
            } else if let Some(import) = access.import {
                let mut local = Module::default();
                self.bind_statement(&mut local, &symbol.container_id, import.statement, None);
                local
                    .bindings
                    .get(access.name)
                    .and_then(|(binding, _)| self.resolve(binding, &access.attributes))
            } else if let Some((binding, binder)) = scope.bindings.get(access.name) {
                if let Some(binder) = binder
                    && *binder != symbol.symbol_id
                {
                    refs.insert(DependencyEdge {
                        to: (*binder).to_string(),
                        kind: EdgeKind::References,
                    });
                }
                self.resolve(binding, &access.attributes)
            } else {
                None
            };
            if let Some((target, last)) = target
                && target.symbol_id != symbol.symbol_id
            {
                let kind = if last || access.kind == EdgeKind::TypeRef {
                    access.kind
                } else {
                    EdgeKind::References
                };
                refs.insert(DependencyEdge {
                    to: target.symbol_id.clone(),
                    kind,
                });
            }
        }
        refs
    }
}

impl Module<'_> {
    fn dependency(&mut self, source: &str, target: &Container, side_effect_only: bool) {
        if target.container_id == source
            || self
                .dependencies
                .iter()
                .any(|entry| entry.container_id == target.container_id)
        {
            return;
        }
        self.dependencies.push(DepOrderEntry {
            container_id: target.container_id.clone(),
            side_effect_only,
        });
    }
}

fn is_named(symbol: &SymbolVersion) -> bool {
    !matches!(symbol.kind.as_str(), "statement" | "unparsed" | "import")
}

fn static_exports(body: &str) -> Option<BTreeSet<String>> {
    let parsed = parse(body)?;
    let [Stmt::Assign(assignment)] = parsed.syntax().body.as_slice() else {
        return None;
    };
    let values = match assignment.value.as_ref() {
        Expr::List(node) => node.elts.as_slice(),
        Expr::Tuple(node) => node.elts.as_slice(),
        _ => return None,
    };
    values
        .iter()
        .map(|value| Some(value.as_string_literal_expr()?.value.to_str().to_string()))
        .collect()
}

pub(crate) fn link(
    context: Option<&Snapshot>,
    partial: &mut Snapshot,
    roots: &BTreeSet<crate::roots::SourceRoot>,
) {
    let view = context.map(|context| {
        let mut view = context.clone();
        let replaced: BTreeSet<_> = partial
            .containers
            .values()
            .map(|container| &container.path_meta)
            .collect();
        view.containers.retain(|id, container| {
            !partial.containers.contains_key(id) && !replaced.contains(&container.path_meta)
        });
        view.symbols
            .retain(|_, symbol| view.containers.contains_key(&symbol.container_id));
        view.containers.extend(partial.containers.clone());
        view.symbols.extend(partial.symbols.clone());
        view
    });
    let index = Index::new(view.as_ref().unwrap_or(partial), roots);
    let refs: Vec<_> = partial
        .live_symbols()
        .filter_map(|(id, symbol)| {
            if symbol.kind == "unparsed" {
                return None;
            }
            let (_, parsed, offset) = parse_body(&symbol.body)?;
            Some((
                id.clone(),
                index.refs(symbol, declarations(parsed.syntax(), offset)),
            ))
        })
        .collect();
    let scopes: Vec<_> = partial
        .containers
        .keys()
        .filter_map(|id| {
            Some((
                id.clone(),
                index.scopes.get(id.as_str())?.dependencies.clone(),
            ))
        })
        .collect();
    for (id, refs) in refs {
        if let Some(symbol) = partial.symbols.get_mut(&id) {
            symbol.refs = refs;
            symbol.rehash();
        }
    }
    for (id, dependencies) in scopes {
        if let Some(container) = partial.containers.get_mut(&id) {
            container.dep_order = dependencies;
            container.rehash();
        }
    }
    partial.compute_id();
}

pub(crate) fn impacted(snapshot: &Snapshot, target: &str) -> BTreeSet<SymbolId> {
    let parent = snapshot
        .symbols
        .get(target)
        .and_then(|symbol| symbol.parent_id.as_deref());
    snapshot
        .live_symbols()
        .filter(|(id, symbol)| {
            Some(id.as_str()) == parent
                || symbol.parent_id.as_deref() == Some(target)
                || symbol
                    .refs
                    .iter()
                    .any(|edge| edge.to == target && edge.kind != EdgeKind::Unresolved)
        })
        .map(|(id, _)| id.clone())
        .collect()
}
