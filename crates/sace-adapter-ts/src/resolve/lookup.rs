//! Module, export, inheritance, and class-member target lookup for TypeScript resolution.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use sace_model::{EdgeKind, Snapshot, SymbolId};

use super::semantic::interfaces::{self, DispatchQuery, MemberLookup};
use super::semantic::{MemberAccess, Request, Target, Usage};
use super::{ClassMembers, Index, Lookup};

pub(super) fn without_occurrence(name: &str) -> &str {
    name.rsplit_once('#')
        .filter(|(_, suffix)| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
        .map_or(name, |(name, _)| name)
}

pub(super) fn class_members<'a>(snapshot: &'a Snapshot, container: &str) -> ClassMembers<'a> {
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

#[derive(Clone)]
pub(super) enum ResolvedModule {
    Graph(PathBuf),
    External,
    Missing,
}

type ModuleRequests = BTreeMap<String, [Option<ResolvedModule>; 2]>;
pub(super) type ModulePathMemo = BTreeMap<PathBuf, Mutex<ModuleRequests>>;

impl Index<'_> {
    pub(super) fn memoize_module_paths(&mut self) {
        self.module_paths = Some(
            self.paths
                .keys()
                .map(|path| (path.clone(), Mutex::default()))
                .collect(),
        );
    }

    pub(super) fn observed_graph_modules(&self) -> BTreeMap<String, BTreeSet<String>> {
        let relative = |path: &Path| {
            let path = path.strip_prefix(&self.root).ok()?.to_str()?;
            Some(if cfg!(windows) {
                path.replace('\\', "/")
            } else {
                path.to_owned()
            })
        };
        let Some(paths) = &self.module_paths else {
            return BTreeMap::new();
        };
        paths
            .iter()
            .filter_map(|(from, requests)| {
                let requests = requests.lock().unwrap_or_else(PoisonError::into_inner);
                let targets: BTreeSet<_> = requests
                    .values()
                    .flat_map(|modes| modes.iter().flatten())
                    .filter_map(|module| match module {
                        ResolvedModule::Graph(path) => relative(path),
                        ResolvedModule::External | ResolvedModule::Missing => None,
                    })
                    .collect();
                if targets.is_empty() {
                    return None;
                }
                Some((relative(from)?, targets))
            })
            .collect()
    }

    pub(super) fn module_path(
        &self,
        from: &Path,
        specifier: &str,
        is_type: bool,
    ) -> ResolvedModule {
        let Some(requests) = self.module_paths.as_ref().and_then(|paths| paths.get(from)) else {
            return self.resolve_module_path(from, specifier, is_type);
        };
        // The same request recurs for each symbol using an import, and through every caller of
        // a re-export. Resolve it once for this pinned workspace, including failed requests.
        let mut requests = requests.lock().unwrap_or_else(PoisonError::into_inner);
        let mode = usize::from(is_type);
        if let Some(resolved) = requests
            .get(specifier)
            .and_then(|modes| modes[mode].as_ref())
        {
            return resolved.clone();
        }
        let resolved = self.resolve_module_path(from, specifier, is_type);
        requests.entry(specifier.to_owned()).or_default()[mode] = Some(resolved.clone());
        resolved
    }

    fn resolve_module_path(&self, from: &Path, specifier: &str, is_type: bool) -> ResolvedModule {
        let resolver = if is_type {
            &self.type_resolver
        } else {
            &self.value_resolver
        };
        match resolver.resolve_file(from, specifier) {
            Ok(resolution) => {
                let path = resolution.into_path_buf();
                let path = match self.files.pinned_alias(&path) {
                    Some(Ok(canonical)) => canonical,
                    Some(Err(_)) => return ResolvedModule::Missing,
                    None => path,
                };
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

    pub(super) fn targets(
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
    pub(super) fn symbol_targets(
        &self,
        owner: Option<&SymbolId>,
        symbol: &SymbolId,
        names: &[String],
        access: MemberAccess,
        targets: &mut BTreeSet<(SymbolId, bool)>,
    ) -> Result<(), String> {
        // @sace-calls direct_member_targets
        // @sace-calls direct_superclasses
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
            let mut queue = VecDeque::from([(symbol.clone(), 0usize)]);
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

    pub(super) fn direct_member_targets(
        &self,
        symbol: &SymbolId,
        name: &str,
        direct: bool,
        access: MemberAccess,
        targets: &mut BTreeSet<(SymbolId, bool)>,
    ) -> bool {
        // @sace-calls member_targets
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
        // @sace-calls resolve_export_symbols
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
}
