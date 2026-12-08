//! Interface, `implements`, `extends`, and abstract-class dispatch index.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::Path;

use oxc_ast::{
    AstKind,
    ast::{Expression, IdentifierReference, PropertyKey, TSSignature, TSType, TSTypeName},
};
use oxc_semantic::Semantic;
use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolMapEntry, SymbolVersion};
use serde::{Deserialize, Serialize};

use super::{BindingId, MemberAccess, Module, Target, Usage, reference_target, symbol_at};
use crate::resolve::without_occurrence;

/// Hard bound on visited type nodes per hierarchy traversal (cycle & fan-out guard).
const MAX_HIERARCHY_VISITS: usize = 512;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::resolve) struct ModuleRelations {
    pub(in crate::resolve) interfaces: BTreeMap<SymbolId, InterfaceInfo>,
    pub(in crate::resolve) classes: BTreeMap<SymbolId, ClassInfo>,
    pub(in crate::resolve) aliases: BTreeMap<SymbolId, Vec<Target>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::resolve) struct InterfaceInfo {
    pub(in crate::resolve) extends: Vec<Target>,
    pub(in crate::resolve) members: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::resolve) struct ClassInfo {
    pub(in crate::resolve) extends: Option<Target>,
    pub(in crate::resolve) implements: Vec<Target>,
}

/// Cross-file type hierarchy built once per resolve pass for bounded deterministic dispatch.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(in crate::resolve) struct TypeHierarchy {
    supertypes: BTreeMap<SymbolId, BTreeSet<SymbolId>>,
    subtypes: BTreeMap<SymbolId, BTreeSet<SymbolId>>,
    class_extends: BTreeMap<SymbolId, BTreeSet<SymbolId>>,
    interface_members: BTreeMap<SymbolId, BTreeSet<String>>,
    aliases: BTreeMap<SymbolId, BTreeSet<SymbolId>>,
}

impl TypeHierarchy {
    /// Combine disjoint source modules' contributions to the same pinned hierarchy.
    pub(in crate::resolve) fn extend(&mut self, other: Self) {
        fn extend_map<K: Ord, V: Ord>(
            target: &mut BTreeMap<K, BTreeSet<V>>,
            source: BTreeMap<K, BTreeSet<V>>,
        ) {
            for (key, values) in source {
                target.entry(key).or_default().extend(values);
            }
        }

        extend_map(&mut self.supertypes, other.supertypes);
        extend_map(&mut self.subtypes, other.subtypes);
        extend_map(&mut self.class_extends, other.class_extends);
        extend_map(&mut self.interface_members, other.interface_members);
        extend_map(&mut self.aliases, other.aliases);
    }

    /// Find the types whose dispatch may change in either hierarchy.
    ///
    /// Look in both directions: a new implementor changes callers of its interface,
    /// while a new base changes callers of its subclasses. An edge removed from the
    /// new hierarchy can still affect both ends of its previous connection.
    pub(in crate::resolve) fn affected_types(
        &self,
        previous: &Self,
        mut affected: BTreeSet<SymbolId>,
    ) -> BTreeSet<SymbolId> {
        fn changed_keys<T: Eq>(
            before: &BTreeMap<SymbolId, T>,
            after: &BTreeMap<SymbolId, T>,
            changed: &mut BTreeSet<SymbolId>,
        ) {
            for (id, value) in before {
                if after.get(id) != Some(value) {
                    changed.insert(id.clone());
                }
            }
            changed.extend(after.keys().filter(|id| !before.contains_key(*id)).cloned());
        }

        changed_keys(&previous.supertypes, &self.supertypes, &mut affected);
        changed_keys(&previous.class_extends, &self.class_extends, &mut affected);
        changed_keys(
            &previous.interface_members,
            &self.interface_members,
            &mut affected,
        );
        changed_keys(&previous.aliases, &self.aliases, &mut affected);

        let mut pending: VecDeque<_> = affected.iter().cloned().collect();
        while let Some(id) = pending.pop_front() {
            for graph in [
                &previous.supertypes,
                &previous.subtypes,
                &self.supertypes,
                &self.subtypes,
            ] {
                for neighbor in graph.get(&id).into_iter().flatten() {
                    if affected.insert(neighbor.clone()) {
                        pending.push_back(neighbor.clone());
                    }
                }
            }
        }
        affected
    }
}

pub(in crate::resolve) type TargetResolver<'a> =
    dyn Fn(&Path, &Target, bool) -> Result<BTreeSet<SymbolId>, String> + 'a;

pub(in crate::resolve) type MemberLookupFn<'a> =
    dyn Fn(&SymbolId, &str, bool) -> Vec<SymbolId> + 'a;

pub(in crate::resolve) type InterfaceMembersFn<'a> =
    dyn Fn(&SymbolId) -> Result<BTreeSet<String>, String> + 'a;

/// Callbacks bridging `TypeHierarchy` to `Index`'s cached member & module tables.
pub(in crate::resolve) struct MemberLookup<'a> {
    pub(in crate::resolve) lookup_member: &'a MemberLookupFn<'a>,
    pub(in crate::resolve) load_interface_members: &'a InterfaceMembersFn<'a>,
}

impl fmt::Debug for MemberLookup<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemberLookup").finish_non_exhaustive()
    }
}

/// Parameters for one member-dispatch query (`target.name`).
#[derive(Clone, Copy, Debug)]
pub(in crate::resolve) struct DispatchQuery<'a> {
    pub(in crate::resolve) owner: &'a SymbolId,
    pub(in crate::resolve) target: &'a SymbolId,
    pub(in crate::resolve) name: &'a str,
    pub(in crate::resolve) direct: bool,
    pub(in crate::resolve) access: MemberAccess,
}

fn bind_root(
    semantic: &Semantic<'_>,
    root: &IdentifierReference<'_>,
    members: Vec<String>,
    bindings: &BTreeMap<BindingId, Target>,
) -> Option<Target> {
    let mut target = reference_target(semantic, root, bindings)?.clone();
    if !members.is_empty() {
        let Target::Import(import) = &mut target else {
            return None;
        };
        import.names.extend(members.into_iter().rev());
    }
    Some(target)
}

fn resolve_type_name(
    semantic: &Semantic<'_>,
    mut name: &TSTypeName<'_>,
    bindings: &BTreeMap<BindingId, Target>,
) -> Option<Target> {
    let mut members = Vec::new();
    while let TSTypeName::QualifiedName(q) = name {
        members.push(q.right.name.to_string());
        name = &q.left;
    }
    let TSTypeName::IdentifierReference(root) = name else {
        return None;
    };
    bind_root(semantic, root, members, bindings)
}

fn resolve_heritage_expr(
    semantic: &Semantic<'_>,
    mut expr: &Expression<'_>,
    bindings: &BTreeMap<BindingId, Target>,
) -> Option<Target> {
    let mut members = Vec::new();
    let root = loop {
        match expr {
            Expression::Identifier(id) => break id,
            Expression::StaticMemberExpression(m) => {
                members.push(m.property.name.to_string());
                expr = &m.object;
            }
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::TSAsExpression(c) => expr = &c.expression,
            _ => return None,
        }
    };
    bind_root(semantic, root, members, bindings)
}

fn extract_alias_targets(
    semantic: &Semantic<'_>,
    ty: &TSType<'_>,
    bindings: &BTreeMap<BindingId, Target>,
    out: &mut Vec<Target>,
    depth: usize,
) {
    if depth >= 16 {
        return;
    }
    match ty {
        TSType::TSParenthesizedType(p) => {
            extract_alias_targets(semantic, &p.type_annotation, bindings, out, depth + 1);
        }
        TSType::TSUnionType(u) => {
            let mut it = u
                .types
                .iter()
                .filter(|b| !matches!(b, TSType::TSNullKeyword(_) | TSType::TSUndefinedKeyword(_)));
            if let Some(first) = it.next()
                && it.next().is_none()
            {
                extract_alias_targets(semantic, first, bindings, out, depth + 1);
            }
        }
        TSType::TSIntersectionType(inter) => {
            for b in &inter.types {
                extract_alias_targets(semantic, b, bindings, out, depth + 1);
            }
        }
        TSType::TSTypeReference(r) => {
            if let TSTypeName::IdentifierReference(id) = &r.type_name
                && id.name == "Readonly"
                && id
                    .reference_id
                    .get()
                    .and_then(|rid| semantic.scoping().get_reference(rid).symbol_id())
                    .is_none()
                && let Some([inner]) = r.type_arguments.as_ref().map(|a| a.params.as_slice())
            {
                extract_alias_targets(semantic, inner, bindings, out, depth + 1);
                return;
            }
            if let Some(t) = resolve_type_name(semantic, &r.type_name, bindings) {
                out.push(t);
            }
        }
        _ => {}
    }
}

fn extract_interface_key(key: &PropertyKey<'_>, computed: bool) -> Option<String> {
    match key {
        PropertyKey::PrivateIdentifier(id) => Some(format!("#{}", id.name)),
        PropertyKey::StringLiteral(lit) => Some(lit.value.to_string()),
        _ if !computed => key.static_name().map(Cow::into_owned),
        _ => None,
    }
}

/// Extract interface, class heritage, `implements`, and type-alias relations from one module.
pub(super) fn collect_relations(
    semantic: &Semantic<'_>,
    maps: &[SymbolMapEntry],
    bindings: &BTreeMap<BindingId, Target>,
    module: &mut Module,
) {
    for node in semantic.nodes().iter() {
        match node.kind() {
            AstKind::TSInterfaceDeclaration(interface) => {
                let Some(owner) = symbol_at(maps, interface.id.span.start)
                    .or_else(|| symbol_at(maps, interface.span.start))
                    .cloned()
                else {
                    continue;
                };
                let info = module
                    .relations
                    .interfaces
                    .entry(owner.clone())
                    .or_default();
                for h in &interface.extends {
                    if let Some(target) = resolve_type_name(semantic, &h.type_name, bindings) {
                        info.extends.push(target.clone());
                        module.uses.entry(owner.clone()).or_default().insert(Usage {
                            target,
                            kind: EdgeKind::Extends,
                            members: Vec::new(),
                            access: MemberAccess::Typed,
                        });
                    }
                }
                for sig in &interface.body.body {
                    let name = match sig {
                        TSSignature::TSMethodSignature(m) => {
                            extract_interface_key(&m.key, m.computed)
                        }
                        TSSignature::TSPropertySignature(p) => {
                            extract_interface_key(&p.key, p.computed)
                        }
                        _ => None,
                    };
                    if let Some(name) = name {
                        info.members.insert(name);
                    }
                }
            }
            AstKind::Class(class) => {
                let nested = semantic.nodes().ancestors(node.id()).skip(1).any(|a| {
                    matches!(
                        a.kind(),
                        AstKind::Function(_)
                            | AstKind::ArrowFunctionExpression(_)
                            | AstKind::MethodDefinition(_)
                            | AstKind::StaticBlock(_)
                    )
                });
                let Some(owner) = (!nested)
                    .then(|| {
                        class
                            .id
                            .as_ref()
                            .and_then(|id| symbol_at(maps, id.span.start))
                            .or_else(|| symbol_at(maps, class.span.start))
                            .cloned()
                    })
                    .flatten()
                else {
                    continue;
                };
                let info = module.relations.classes.entry(owner.clone()).or_default();
                if let Some(h) = &class.heritage
                    && let Some(target) = resolve_heritage_expr(semantic, &h.expression, bindings)
                {
                    info.extends = Some(target.clone());
                    module.uses.entry(owner.clone()).or_default().insert(Usage {
                        target,
                        kind: EdgeKind::Extends,
                        members: Vec::new(),
                        access: MemberAccess::Static,
                    });
                }
                for imp in &class.implements {
                    if let Some(target) = resolve_type_name(semantic, &imp.expression, bindings) {
                        info.implements.push(target.clone());
                        module.uses.entry(owner.clone()).or_default().insert(Usage {
                            target,
                            kind: EdgeKind::Implements,
                            members: Vec::new(),
                            access: MemberAccess::Static,
                        });
                    }
                }
            }
            AstKind::TSTypeAliasDeclaration(alias) => {
                let Some(owner) = symbol_at(maps, alias.id.span.start)
                    .or_else(|| symbol_at(maps, alias.span.start))
                    .cloned()
                else {
                    continue;
                };
                let mut targets = Vec::new();
                extract_alias_targets(semantic, &alias.type_annotation, bindings, &mut targets, 0);
                if !targets.is_empty() {
                    module
                        .relations
                        .aliases
                        .entry(owner)
                        .or_default()
                        .extend(targets);
                }
            }
            _ => {}
        }
    }
}

fn add_supertype(hierarchy: &mut TypeHierarchy, sub: &SymbolId, sup: &SymbolId) {
    hierarchy
        .supertypes
        .entry(sub.clone())
        .or_default()
        .insert(sup.clone());
    hierarchy
        .subtypes
        .entry(sup.clone())
        .or_default()
        .insert(sub.clone());
}

/// Build the cross-file type hierarchy once per resolve pass.
/// When `override_containers` is `Some`, seeds from existing snapshot edges for untouched
/// containers and overlays freshly analyzed `modules`.
pub(in crate::resolve) fn build_hierarchy(
    snapshot: &Snapshot,
    override_containers: Option<&BTreeSet<&str>>,
    modules: &[(&Path, &Module)],
    resolve_target: &TargetResolver<'_>,
) -> Result<TypeHierarchy, String> {
    let mut hierarchy = TypeHierarchy::default();
    if let Some(skip) = override_containers {
        for (sid, sv) in snapshot.live_symbols() {
            if sv.language != crate::LANGUAGE || skip.contains(sv.container_id.as_str()) {
                continue;
            }
            for edge in &sv.refs {
                if &edge.to == sid {
                    continue;
                }
                match edge.kind {
                    EdgeKind::Implements if sv.kind == "class" => {
                        add_supertype(&mut hierarchy, sid, &edge.to);
                    }
                    EdgeKind::Extends if matches!(sv.kind.as_str(), "class" | "interface") => {
                        add_supertype(&mut hierarchy, sid, &edge.to);
                        if sv.kind == "class" {
                            hierarchy
                                .class_extends
                                .entry(sid.clone())
                                .or_default()
                                .insert(edge.to.clone());
                        }
                    }
                    EdgeKind::TypeRef
                        if sv.kind == "type"
                            && snapshot.symbols.get(&edge.to).is_some_and(|t| {
                                t.alive && matches!(t.kind.as_str(), "interface" | "class" | "type")
                            }) =>
                    {
                        hierarchy
                            .aliases
                            .entry(sid.clone())
                            .or_default()
                            .insert(edge.to.clone());
                        add_supertype(&mut hierarchy, sid, &edge.to);
                    }
                    _ => {}
                }
            }
        }
    }
    for &(path, module) in modules {
        for (iface_id, info) in &module.relations.interfaces {
            if !snapshot
                .symbols
                .get(iface_id)
                .is_some_and(|s| s.alive && s.kind == "interface")
            {
                continue;
            }
            hierarchy
                .interface_members
                .entry(iface_id.clone())
                .or_default()
                .extend(info.members.iter().cloned());
            for sup in &info.extends {
                for sup_id in resolve_target(path, sup, true)? {
                    if &sup_id != iface_id {
                        add_supertype(&mut hierarchy, iface_id, &sup_id);
                    }
                }
            }
        }
        for (class_id, info) in &module.relations.classes {
            if !snapshot
                .symbols
                .get(class_id)
                .is_some_and(|s| s.alive && s.kind == "class")
            {
                continue;
            }
            if let Some(ext) = &info.extends {
                let mut bases = resolve_target(path, ext, false)?;
                if bases.is_empty() {
                    bases = resolve_target(path, ext, true)?;
                }
                for base_id in bases {
                    if &base_id != class_id {
                        hierarchy
                            .class_extends
                            .entry(class_id.clone())
                            .or_default()
                            .insert(base_id.clone());
                        add_supertype(&mut hierarchy, class_id, &base_id);
                    }
                }
            }
            for imp in &info.implements {
                for iface_id in resolve_target(path, imp, true)? {
                    if &iface_id != class_id {
                        add_supertype(&mut hierarchy, class_id, &iface_id);
                    }
                }
            }
        }
        for (alias_id, targets) in &module.relations.aliases {
            if !snapshot
                .symbols
                .get(alias_id)
                .is_some_and(|s| s.alive && s.kind == "type")
            {
                continue;
            }
            for target in targets {
                for resolved in resolve_target(path, target, true)? {
                    if &resolved != alias_id {
                        hierarchy
                            .aliases
                            .entry(alias_id.clone())
                            .or_default()
                            .insert(resolved.clone());
                        add_supertype(&mut hierarchy, alias_id, &resolved);
                    }
                }
            }
        }
    }
    Ok(hierarchy)
}

fn walk_type_graph(
    graph: &BTreeMap<SymbolId, BTreeSet<SymbolId>>,
    start: &SymbolId,
) -> Vec<SymbolId> {
    let mut visited = BTreeSet::from([start.clone()]);
    let mut queue = VecDeque::from([start.clone()]);
    let mut result = Vec::new();
    while let Some(current) = queue.pop_front() {
        let Some(neighbors) = graph.get(&current) else {
            continue;
        };
        for neighbor in neighbors {
            if visited.len() >= MAX_HIERARCHY_VISITS || !visited.insert(neighbor.clone()) {
                continue;
            }
            result.push(neighbor.clone());
            queue.push_back(neighbor.clone());
        }
    }
    result
}

fn is_inheritable(snapshot: &Snapshot, id: &SymbolId) -> bool {
    snapshot
        .symbols
        .get(id)
        .is_some_and(|sym| sym.alive && sym.visibility != "private")
}

fn method_short_name<'a>(symbol: &'a SymbolVersion, parent: &SymbolVersion) -> &'a str {
    let name = without_occurrence(&symbol.display_name);
    let prefix = without_occurrence(&parent.display_name);
    name.strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('.'))
        .unwrap_or(name)
}

fn resolve_iface_members(
    hierarchy: &TypeHierarchy,
    iface_id: &SymbolId,
    lookup: &MemberLookup<'_>,
) -> Result<BTreeSet<String>, String> {
    if let Some(members) = hierarchy.interface_members.get(iface_id) {
        return Ok(members.clone());
    }
    (lookup.load_interface_members)(iface_id)
}

fn expand_type_roots(
    hierarchy: &TypeHierarchy,
    snapshot: &Snapshot,
    start: &SymbolId,
) -> Vec<SymbolId> {
    let Some(sym) = snapshot.symbols.get(start).filter(|s| s.alive) else {
        return Vec::new();
    };
    if sym.kind != "type" {
        return vec![start.clone()];
    }
    let mut roots = Vec::new();
    let mut visited = BTreeSet::from([start.clone()]);
    let mut queue = VecDeque::from([start.clone()]);
    while let Some(current) = queue.pop_front() {
        let Some(nexts) = hierarchy.aliases.get(&current) else {
            continue;
        };
        for next in nexts {
            if visited.len() >= MAX_HIERARCHY_VISITS || !visited.insert(next.clone()) {
                continue;
            }
            if let Some(next_sym) = snapshot.symbols.get(next).filter(|s| s.alive) {
                if next_sym.kind == "type" {
                    queue.push_back(next.clone());
                } else {
                    roots.push(next.clone());
                }
            }
        }
    }
    roots
}

fn nearest_inherited_member(
    hierarchy: &TypeHierarchy,
    snapshot: &Snapshot,
    lookup: &MemberLookup<'_>,
    class_id: &SymbolId,
    name: &str,
    is_static: bool,
) -> Vec<SymbolId> {
    let mut visited = BTreeSet::from([class_id.clone()]);
    let mut queue = VecDeque::from([class_id.clone()]);
    while let Some(current) = queue.pop_front() {
        let Some(parents) = hierarchy.class_extends.get(&current) else {
            continue;
        };
        for parent in parents {
            if visited.len() >= MAX_HIERARCHY_VISITS || !visited.insert(parent.clone()) {
                continue;
            }
            let found: Vec<_> = (lookup.lookup_member)(parent, name, is_static)
                .into_iter()
                .filter(|id| is_static || is_inheritable(snapshot, id))
                .collect();
            if !found.is_empty() {
                return found;
            }
            queue.push_back(parent.clone());
        }
    }
    Vec::new()
}

fn dispatch_interface_member(
    hierarchy: &TypeHierarchy,
    snapshot: &Snapshot,
    lookup: &MemberLookup<'_>,
    iface_id: &SymbolId,
    query: DispatchQuery<'_>,
    targets: &mut BTreeSet<(SymbolId, bool)>,
) -> Result<(), String> {
    let mut declared = false;
    let mut ancestors = vec![iface_id.clone()];
    ancestors.extend(walk_type_graph(&hierarchy.supertypes, iface_id));
    for anc_id in ancestors {
        let Some(anc) = snapshot.symbols.get(&anc_id).filter(|sym| sym.alive) else {
            continue;
        };
        match anc.kind.as_str() {
            "interface" => {
                if resolve_iface_members(hierarchy, &anc_id, lookup)?.contains(query.name) {
                    targets.insert((anc_id, query.direct));
                    declared = true;
                }
            }
            "class" => {
                for m in (lookup.lookup_member)(&anc_id, query.name, false) {
                    if is_inheritable(snapshot, &m) {
                        targets.insert((m, query.direct));
                        declared = true;
                    }
                }
            }
            _ => {}
        }
    }
    if !declared {
        targets.insert((iface_id.clone(), query.direct));
    }
    for sub_id in walk_type_graph(&hierarchy.subtypes, iface_id) {
        if !snapshot
            .symbols
            .get(&sub_id)
            .is_some_and(|s| s.alive && s.kind == "class")
        {
            continue;
        }
        let direct_members: Vec<_> = (lookup.lookup_member)(&sub_id, query.name, false)
            .into_iter()
            .filter(|id| is_inheritable(snapshot, id))
            .collect();
        if direct_members.is_empty() {
            for m in
                nearest_inherited_member(hierarchy, snapshot, lookup, &sub_id, query.name, false)
            {
                targets.insert((m, query.direct));
            }
        } else {
            for m in direct_members {
                targets.insert((m, query.direct));
            }
        }
    }
    Ok(())
}

/// Resolve interface-dispatched and inheritance-dispatched member targets for `query`.
pub(in crate::resolve) fn dispatch_member_targets(
    hierarchy: &TypeHierarchy,
    snapshot: &Snapshot,
    lookup: &MemberLookup<'_>,
    query: DispatchQuery<'_>,
    targets: &mut BTreeSet<(SymbolId, bool)>,
) -> Result<(), String> {
    if query.name == "constructor" || query.name.starts_with('#') {
        return Ok(());
    }
    if matches!(
        query.access,
        MemberAccess::Static | MemberAccess::StaticReceiver
    ) {
        if (lookup.lookup_member)(query.target, query.name, true).is_empty() {
            for m in nearest_inherited_member(
                hierarchy,
                snapshot,
                lookup,
                query.target,
                query.name,
                true,
            ) {
                targets.insert((m, query.direct));
            }
        }
        return Ok(());
    }
    for root in expand_type_roots(hierarchy, snapshot, query.target) {
        let Some(root_sym) = snapshot.symbols.get(&root).filter(|s| s.alive) else {
            continue;
        };
        match root_sym.kind.as_str() {
            "interface" => {
                dispatch_interface_member(hierarchy, snapshot, lookup, &root, query, targets)?;
            }
            "class" => {
                if (lookup.lookup_member)(&root, query.name, false).is_empty() {
                    for m in nearest_inherited_member(
                        hierarchy, snapshot, lookup, &root, query.name, false,
                    ) {
                        targets.insert((m, query.direct));
                    }
                }
                let allow_down = match query.access {
                    MemberAccess::Typed => true,
                    MemberAccess::Instance => snapshot
                        .symbols
                        .get(query.owner)
                        .is_some_and(|s| s.parent_id.as_ref() == Some(&root)),
                    MemberAccess::Static | MemberAccess::StaticReceiver => false,
                };
                if allow_down {
                    for sub_id in walk_type_graph(&hierarchy.subtypes, &root) {
                        if snapshot
                            .symbols
                            .get(&sub_id)
                            .is_some_and(|s| s.alive && s.kind == "class")
                        {
                            for m in (lookup.lookup_member)(&sub_id, query.name, false) {
                                if is_inheritable(snapshot, &m) {
                                    targets.insert((m, query.direct));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Emit `EdgeKind::Implements` edges for methods satisfying interface contracts or superclass
/// overrides, plus alias-expanded `Implements` edges on implementing classes.
pub(in crate::resolve) fn extra_symbol_edges(
    hierarchy: &TypeHierarchy,
    snapshot: &Snapshot,
    lookup: &MemberLookup<'_>,
    owner_id: &SymbolId,
    edges: &mut BTreeSet<DependencyEdge>,
) -> Result<(), String> {
    let Some(owner) = snapshot.symbols.get(owner_id).filter(|s| s.alive) else {
        return Ok(());
    };
    if owner.kind == "class" {
        if let Some(supers) = hierarchy.supertypes.get(owner_id) {
            for sup in supers {
                if snapshot
                    .symbols
                    .get(sup)
                    .is_some_and(|s| s.alive && s.kind == "type")
                {
                    for expanded in expand_type_roots(hierarchy, snapshot, sup) {
                        if &expanded != owner_id
                            && snapshot.symbols.get(&expanded).is_some_and(|s| {
                                s.alive && matches!(s.kind.as_str(), "interface" | "class")
                            })
                        {
                            edges.insert(DependencyEdge {
                                to: expanded,
                                kind: EdgeKind::Implements,
                            });
                        }
                    }
                }
            }
        }
        return Ok(());
    }
    if owner.kind != "method"
        || owner.contract.surface.starts_with("method static ")
        || owner.visibility == "private"
    {
        return Ok(());
    }
    let Some(class_id) = &owner.parent_id else {
        return Ok(());
    };
    let Some(parent) = snapshot
        .symbols
        .get(class_id)
        .filter(|s| s.alive && s.kind == "class")
    else {
        return Ok(());
    };
    let member_name = method_short_name(owner, parent);
    if member_name == "constructor" || member_name.starts_with('#') {
        return Ok(());
    }
    for anc_id in walk_type_graph(&hierarchy.supertypes, class_id) {
        let Some(anc) = snapshot.symbols.get(&anc_id).filter(|s| s.alive) else {
            continue;
        };
        match anc.kind.as_str() {
            "interface" => {
                if resolve_iface_members(hierarchy, &anc_id, lookup)?.contains(member_name) {
                    edges.insert(DependencyEdge {
                        to: anc_id,
                        kind: EdgeKind::Implements,
                    });
                }
            }
            "class" => {
                for base_m in (lookup.lookup_member)(&anc_id, member_name, false) {
                    if &base_m != owner_id && is_inheritable(snapshot, &base_m) {
                        edges.insert(DependencyEdge {
                            to: base_m,
                            kind: EdgeKind::Implements,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        DispatchQuery, MemberLookup, build_hierarchy, collect_relations, dispatch_member_targets,
        extra_symbol_edges,
    };
    use crate::resolve::semantic::{MemberAccess, Module, Target};
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::SourceType;
    use sace_model::{Snapshot, SymbolId};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    #[test]
    fn cyclic_interfaces_terminate_cleanly() -> Result<(), String> {
        let source = "export interface A extends B { ping(): void; }\nexport interface B extends A { pong(): void; }\n";
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, source, SourceType::ts()).parse();
        let built = SemanticBuilder::new_compiler()
            .with_build_nodes(true)
            .build(&parsed.program);
        let mut module = Module::default();
        collect_relations(&built.semantic, &[], &BTreeMap::new(), &mut module);
        let snap = Snapshot::default();
        let path = Path::new("cycle.ts");
        let resolve_target = |_p: &Path, target: &Target, _is_type: bool| {
            Ok(match target {
                Target::Symbol(id) => BTreeSet::from([id.clone()]),
                Target::Import(_) => BTreeSet::new(),
            })
        };
        let full = build_hierarchy(&snap, None, &[(path, &module)], &resolve_target)?;
        let partial = build_hierarchy(
            &snap,
            Some(&BTreeSet::new()),
            &[(path, &module)],
            &resolve_target,
        )?;
        let lookup = MemberLookup {
            lookup_member: &|_, _, _| Vec::new(),
            load_interface_members: &|_| Ok(BTreeSet::new()),
        };
        let id = SymbolId::from("A");
        let mut targets = BTreeSet::new();
        dispatch_member_targets(
            &full,
            &snap,
            &lookup,
            DispatchQuery {
                owner: &id,
                target: &id,
                name: "ping",
                direct: true,
                access: MemberAccess::Typed,
            },
            &mut targets,
        )?;
        let mut edges = BTreeSet::new();
        extra_symbol_edges(&partial, &snap, &lookup, &id, &mut edges)?;
        assert!(targets.is_empty());
        assert!(edges.is_empty());
        Ok(())
    }
}
