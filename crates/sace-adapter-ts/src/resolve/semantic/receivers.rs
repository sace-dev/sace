//! Receiver hints tied to Oxc's lexical bindings and class nodes.

use std::collections::{BTreeMap, BTreeSet};

use oxc_ast::{
    AstKind,
    ast::{
        Class, ClassElement, Expression, IdentifierReference, MethodDefinitionKind, PropertyKey,
        TSType, TSTypeName, TSTypeOperatorOperator,
    },
};
use oxc_semantic::{AstNode, NodeId, Semantic};
use oxc_span::{GetSpan, Span};
use sace_model::{EdgeKind, SymbolMapEntry};

use super::{
    BindingId, MemberAccess, MemberCallSite, Target, Usage, reference_target, reference_use_call,
    symbol_at,
};

type Bindings = BTreeMap<BindingId, Target>;

const MAX_LOCAL_INHERITANCE_DEPTH: usize = 64;

#[derive(Default)]
pub(super) struct Receivers {
    locals: BTreeMap<BindingId, Option<LocalReceiver>>,
    fields: BTreeMap<NodeId, BTreeMap<(bool, String), Target>>,
}

struct LocalReceiver {
    target: Target,
    only_at: Option<NodeId>,
}

impl LocalReceiver {
    fn at(&self, node: NodeId) -> Option<&Target> {
        self.only_at
            .is_none_or(|first| first == node)
            .then_some(&self.target)
    }
}

impl Receivers {
    /// Resolves receiver-qualified usages, `extends` heritage clauses, and `this`/`super` access.
    pub(super) fn usage(
        &mut self,
        semantic: &Semantic<'_>,
        node: &AstNode<'_>,
        maps: &[SymbolMapEntry],
        bindings: &Bindings,
    ) -> Option<(Usage, Option<MemberCallSite>)> {
        match node.kind() {
            AstKind::IdentifierReference(id) => {
                let reference = semantic.scoping().get_reference(id.reference_id.get()?);
                if !reference.flags().is_type()
                    && let Some(binding) = reference.symbol_id()
                    && let Some(target) = self
                        .locals
                        .entry(binding)
                        .or_insert_with(|| local_target(semantic, binding, bindings))
                        .as_ref()
                        .and_then(|receiver| receiver.at(node.id()))
                {
                    let (mut usage, call_site) =
                        reference_use_call(semantic, node.id(), id.span, target.clone(), false);
                    if !usage.members.is_empty() {
                        usage.access = MemberAccess::Typed;
                        return Some((usage, call_site));
                    }
                }
                let target = reference_target(semantic, id, bindings)?;
                let is_type = reference.flags().is_type();
                if !is_type
                    && let Some(found) = new_expression_usage(semantic, node.id(), id.span, target)
                {
                    return Some(found);
                }
                let (mut usage, call_site) =
                    reference_use_call(semantic, node.id(), id.span, target.clone(), is_type);
                if !is_type && is_class_heritage(semantic, node.id(), id.span, maps) {
                    usage.kind = EdgeKind::Extends;
                }
                Some((usage, call_site))
            }
            AstKind::ThisExpression(_) | AstKind::Super(_) => {
                let (class_node, class, is_static) = enclosing_class(semantic, node.id())?;
                let is_super = matches!(node.kind(), AstKind::Super(_));
                let target = if is_super {
                    expression_target(semantic, &class.heritage.as_ref()?.expression, bindings)?
                } else {
                    Target::Symbol(symbol_at(maps, class.span.start)?.clone())
                };
                let (mut usage, call_site) =
                    reference_use_call(semantic, node.id(), node.kind().span(), target, false);
                let first = usage.members.first()?;
                if !is_super
                    && usage.members.len() > 1
                    && let Some(target) = lookup_field(
                        semantic,
                        &mut self.fields,
                        class_node,
                        class,
                        is_static,
                        first,
                        bindings,
                    )
                {
                    usage.target = target;
                    usage.members.remove(0);
                    usage.access = MemberAccess::Typed;
                } else {
                    usage.access = if is_static {
                        MemberAccess::StaticReceiver
                    } else {
                        MemberAccess::Instance
                    };
                }
                Some((usage, call_site))
            }
            _ => None,
        }
    }
}

/// Returns `true` when `node` is the root identifier of the enclosing class symbol's
/// `extends <expr>` heritage clause (for example `Base`, `(Base)`, or `ns.Base`).
fn is_class_heritage(
    semantic: &Semantic<'_>,
    node: NodeId,
    mut span: Span,
    maps: &[SymbolMapEntry],
) -> bool {
    let Some(owner) = symbol_at(maps, span.start) else {
        return false;
    };
    for ancestor in semantic.nodes().ancestors(node) {
        match ancestor.kind() {
            AstKind::ParenthesizedExpression(expr) if expr.expression.span() == span => {
                span = expr.span;
            }
            AstKind::StaticMemberExpression(member) if member.object.span() == span => {
                span = member.span;
            }
            AstKind::Class(class) => {
                let matches_heritage = class
                    .heritage
                    .as_ref()
                    .is_some_and(|heritage| heritage.expression.span() == span);
                if !matches_heritage || symbol_at(maps, class.span.start) != Some(owner) {
                    return false;
                }
                // Ignore inner class expressions embedded inside another class symbol
                // (e.g. `class Outer extends Base { field = class extends Other {}; }`).
                return !semantic.nodes().ancestors(ancestor.id()).any(|outer| {
                    matches!(
                        outer.kind(),
                        AstKind::Class(outer_class)
                            if symbol_at(maps, outer_class.span.start) == Some(owner)
                    )
                });
            }
            _ => return false,
        }
    }
    false
}

/// Resolves direct member calls/accesses on a constructed receiver such as
/// `new Sub().sign()` or `new ns.Sub().sign()`.
fn new_expression_usage(
    semantic: &Semantic<'_>,
    node: NodeId,
    mut span: Span,
    target: &Target,
) -> Option<(Usage, Option<MemberCallSite>)> {
    let mut prefix_members = Vec::new();
    for ancestor in semantic.nodes().ancestors(node) {
        match ancestor.kind() {
            AstKind::ParenthesizedExpression(expr) if expr.expression.span() == span => {
                span = expr.span;
            }
            AstKind::StaticMemberExpression(member) if member.object.span() == span => {
                prefix_members.push(member.property.name.to_string());
                span = member.span;
            }
            AstKind::NewExpression(new_expr) if new_expr.callee.span() == span => {
                let mut callee_target = target.clone();
                if !prefix_members.is_empty() {
                    let Target::Import(import) = &mut callee_target else {
                        return None;
                    };
                    import.names.extend(prefix_members);
                }
                let (mut usage, call_site) = reference_use_call(
                    semantic,
                    ancestor.id(),
                    new_expr.span,
                    callee_target,
                    false,
                );
                if usage.members.is_empty() {
                    return None;
                }
                usage.access = MemberAccess::Typed;
                return Some((usage, call_site));
            }
            _ => return None,
        }
    }
    None
}

fn local_superclass<'a>(
    semantic: &Semantic<'a>,
    class: &'a Class<'a>,
) -> Option<(NodeId, &'a Class<'a>)> {
    let mut expr = &class.heritage.as_ref()?.expression;
    while let Expression::ParenthesizedExpression(parenthesized) = expr {
        expr = &parenthesized.expression;
    }
    let Expression::Identifier(id) = expr else {
        return None;
    };
    let binding = semantic
        .scoping()
        .get_reference(id.reference_id.get()?)
        .symbol_id()?;
    let decl_node = semantic.scoping().symbol_declaration(binding);
    let AstKind::Class(super_class) = semantic.nodes().kind(decl_node) else {
        return None;
    };
    Some((decl_node, super_class))
}

/// Looks up a typed field on `class` or any same-file superclass in its `extends` chain.
fn lookup_field<'a>(
    semantic: &Semantic<'a>,
    cache: &mut BTreeMap<NodeId, BTreeMap<(bool, String), Target>>,
    class_node: NodeId,
    class: &'a Class<'a>,
    is_static: bool,
    name: &str,
    bindings: &Bindings,
) -> Option<Target> {
    let key = (is_static, name.to_owned());
    if let Some(target) = cache
        .entry(class_node)
        .or_insert_with(|| fields(semantic, class, bindings))
        .get(&key)
    {
        return Some(target.clone());
    }
    if name.starts_with('#') {
        return None;
    }

    let mut visited = BTreeSet::new();
    visited.insert(class_node);
    let mut current = class;
    for _ in 0..MAX_LOCAL_INHERITANCE_DEPTH {
        let (super_node, super_class) = local_superclass(semantic, current)?;
        if !visited.insert(super_node) {
            return None;
        }
        if let Some(target) = cache
            .entry(super_node)
            .or_insert_with(|| fields(semantic, super_class, bindings))
            .get(&key)
        {
            return Some(target.clone());
        }
        current = super_class;
    }
    None
}

fn local_target(
    semantic: &Semantic<'_>,
    id: BindingId,
    bindings: &Bindings,
) -> Option<LocalReceiver> {
    let scoping = semantic.scoping();
    let declaration = scoping.symbol_declaration(id);
    let annotation = match semantic.nodes().kind(declaration) {
        AstKind::FormalParameter(param) if param.pattern.get_binding_identifier().is_some() => {
            param.type_annotation.as_ref()?
        }
        AstKind::VariableDeclarator(var) if var.id.get_binding_identifier().is_some() => {
            if let Some(annotation) = &var.type_annotation {
                annotation
            } else if let Some(Expression::NewExpression(init)) = &var.init
                && !scoping.symbol_is_mutated(id)
            {
                return Some(LocalReceiver {
                    target: expression_target(semantic, &init.callee, bindings)?,
                    only_at: None,
                });
            } else if var.init.is_none() && !scoping.symbol_is_mutated(id) {
                // An earlier use can narrow the receiver to a subtype or an override.
                // Without control-flow analysis, infer only at its first value read.
                return Some(LocalReceiver {
                    target: loop_element_target(semantic, declaration, bindings)?,
                    only_at: Some(first_binding_read(semantic, id)?),
                });
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(LocalReceiver {
        target: type_target(semantic, &annotation.type_annotation, bindings)?,
        only_at: None,
    })
}

fn first_binding_read(semantic: &Semantic<'_>, binding: BindingId) -> Option<NodeId> {
    semantic
        .scoping()
        .get_resolved_references(binding)
        .filter_map(|reference| reference.is_read().then_some(reference.node_id()))
        .min_by_key(|&node| semantic.nodes().kind(node).span().start)
}

/// The receiver type introduced by a plain `for ... of` binding over a known built-in iterable.
fn loop_element_target(
    semantic: &Semantic<'_>,
    declaration: NodeId,
    bindings: &Bindings,
) -> Option<Target> {
    let nodes = semantic.nodes();
    let list = nodes.parent_id(declaration);
    let AstKind::VariableDeclaration(vars) = nodes.kind(list) else {
        return None;
    };
    let loop_node = nodes.parent_id(list);
    let AstKind::ForOfStatement(iteration) = nodes.kind(loop_node) else {
        return None;
    };
    if vars.kind.is_var() || iteration.r#await || iteration.left.span() != vars.span {
        return None;
    }
    match iteration.right.without_parentheses() {
        Expression::Identifier(name) => {
            let scoping = semantic.scoping();
            let id = scoping
                .get_reference(name.reference_id.get()?)
                .symbol_id()?;
            if first_binding_read(semantic, id) != Some(name.node_id.get()) {
                return None;
            }
            match nodes.kind(scoping.symbol_declaration(id)) {
                AstKind::FormalParameter(param) => iterable_element_from_type(
                    semantic,
                    &param.type_annotation.as_ref()?.type_annotation,
                    bindings,
                ),
                AstKind::VariableDeclarator(var) => {
                    if let Some(annotation) = &var.type_annotation {
                        iterable_element_from_type(semantic, &annotation.type_annotation, bindings)
                    } else if !scoping.symbol_is_mutated(id) {
                        iterable_element_from_new(semantic, var.init.as_ref()?, bindings)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
        Expression::StaticMemberExpression(member)
            if matches!(
                member.object.without_parentheses(),
                Expression::ThisExpression(_)
            ) =>
        {
            iterable_field_element(semantic, loop_node, &member.property.name, bindings)
        }
        Expression::PrivateFieldExpression(member)
            if matches!(
                member.object.without_parentheses(),
                Expression::ThisExpression(_)
            ) =>
        {
            let name = format!("#{}", member.field.name);
            iterable_field_element(semantic, loop_node, &name, bindings)
        }
        expr => iterable_element_from_new(semantic, expr, bindings),
    }
}

fn iterable_field_element(
    semantic: &Semantic<'_>,
    node: NodeId,
    name: &str,
    bindings: &Bindings,
) -> Option<Target> {
    let nodes = semantic.nodes();
    let body = nodes.parent_id(node);
    // A preceding read of `this` could narrow a field, including via an alias of `this`.
    // Stay in the function body and avoid assuming type flow across conditional/nested loops.
    if !matches!(nodes.kind(body), AstKind::FunctionBody(_))
        || nodes.ancestors(body).any(|node| {
            matches!(node.kind(), AstKind::Function(function) if function.this_param.is_some())
        })
        || nodes
            .iter()
            .skip(body.index() + 1)
            .take(node.index().saturating_sub(body.index() + 1))
            .any(|node| matches!(node.kind(), AstKind::ThisExpression(_)))
    {
        return None;
    }
    let (_, class, is_static) = enclosing_class(semantic, node)?;
    for element in &class.body.body {
        let ClassElement::PropertyDefinition(property) = element else {
            continue;
        };
        if property.r#static != is_static
            || field_name(&property.key, property.computed).as_deref() != Some(name)
        {
            continue;
        }
        return if let Some(annotation) = &property.type_annotation {
            iterable_element_from_type(semantic, &annotation.type_annotation, bindings)
        } else if property.readonly {
            iterable_element_from_new(semantic, property.value.as_ref()?, bindings)
        } else {
            None
        };
    }
    None
}

fn iterable_element_from_type(
    semantic: &Semantic<'_>,
    mut ty: &TSType<'_>,
    bindings: &Bindings,
) -> Option<Target> {
    while let TSType::TSTypeOperatorType(operator) = ty {
        if operator.operator != TSTypeOperatorOperator::Readonly {
            return None;
        }
        ty = &operator.type_annotation;
    }
    let element = match ty {
        TSType::TSArrayType(array) => &array.element_type,
        TSType::TSTypeReference(reference) => {
            let TSTypeName::IdentifierReference(id) = &reference.type_name else {
                return None;
            };
            if !builtin_collection(
                semantic,
                id,
                &["Array", "ReadonlyArray", "Set", "ReadonlySet"],
            ) {
                return None;
            }
            let [element] = reference.type_arguments.as_ref()?.params.as_slice() else {
                return None;
            };
            element
        }
        _ => return None,
    };
    type_target(semantic, element, bindings)
}

fn iterable_element_from_new(
    semantic: &Semantic<'_>,
    expr: &Expression<'_>,
    bindings: &Bindings,
) -> Option<Target> {
    let Expression::NewExpression(new) = expr.without_parentheses() else {
        return None;
    };
    let Expression::Identifier(id) = new.callee.without_parentheses() else {
        return None;
    };
    if !builtin_collection(semantic, id, &["Array", "Set"]) {
        return None;
    }
    let [element] = new.type_arguments.as_ref()?.params.as_slice() else {
        return None;
    };
    type_target(semantic, element, bindings)
}

fn builtin_collection(
    semantic: &Semantic<'_>,
    id: &IdentifierReference<'_>,
    names: &[&str],
) -> bool {
    names.contains(&id.name.as_str())
        && id
            .reference_id
            .get()
            .is_some_and(|id| semantic.scoping().get_reference(id).symbol_id().is_none())
}

fn field_name(key: &PropertyKey<'_>, computed: bool) -> Option<String> {
    match key {
        PropertyKey::PrivateIdentifier(key) => Some(format!("#{}", key.name)),
        PropertyKey::StringLiteral(key) => Some(key.value.to_string()),
        key if !computed => key.static_name().map(std::borrow::Cow::into_owned),
        _ => None,
    }
}

fn fields(
    semantic: &Semantic<'_>,
    class: &Class<'_>,
    bindings: &Bindings,
) -> BTreeMap<(bool, String), Target> {
    let mut fields = BTreeMap::new();
    for element in &class.body.body {
        match element {
            ClassElement::PropertyDefinition(property) => {
                if let Some(name) = field_name(&property.key, property.computed) {
                    let target = if let Some(annotation) = &property.type_annotation {
                        type_target(semantic, &annotation.type_annotation, bindings)
                    } else if property.readonly
                        && let Some(Expression::NewExpression(init)) = &property.value
                    {
                        expression_target(semantic, &init.callee, bindings)
                    } else {
                        None
                    };
                    if let Some(target) = target {
                        fields.insert((property.r#static, name), target);
                    }
                }
            }
            ClassElement::MethodDefinition(method)
                if method.kind == MethodDefinitionKind::Constructor =>
            {
                for param in &method.value.params.items {
                    if (param.accessibility.is_some() || param.readonly || param.r#override)
                        && let Some(id) = param.pattern.get_binding_identifier()
                        && let Some(annotation) = &param.type_annotation
                        && let Some(target) =
                            type_target(semantic, &annotation.type_annotation, bindings)
                    {
                        fields.insert((false, id.name.to_string()), target);
                    }
                }
            }
            _ => {}
        }
    }
    fields
}

fn enclosing_class<'a>(
    semantic: &Semantic<'a>,
    node: NodeId,
) -> Option<(NodeId, &'a Class<'a>, bool)> {
    let mut is_static = None;
    for ancestor in semantic.nodes().ancestors(node) {
        match ancestor.kind() {
            AstKind::Function(_)
                if !matches!(
                    semantic.nodes().parent_kind(ancestor.id()),
                    AstKind::MethodDefinition(_)
                ) =>
            {
                return None;
            }
            AstKind::MethodDefinition(method) => is_static = Some(method.r#static),
            AstKind::PropertyDefinition(property) => is_static = Some(property.r#static),
            AstKind::StaticBlock(_) => is_static = Some(true),
            AstKind::Class(class) => return Some((ancestor.id(), class, is_static?)),
            _ => {}
        }
    }
    None
}

fn qualified_target(
    semantic: &Semantic<'_>,
    root: &IdentifierReference<'_>,
    members: Vec<String>,
    bindings: &Bindings,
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

fn expression_target(
    semantic: &Semantic<'_>,
    mut expr: &Expression<'_>,
    bindings: &Bindings,
) -> Option<Target> {
    let mut members = Vec::new();
    loop {
        match expr {
            Expression::Identifier(id) => return qualified_target(semantic, id, members, bindings),
            Expression::StaticMemberExpression(member) => {
                members.push(member.property.name.to_string());
                expr = &member.object;
            }
            Expression::ParenthesizedExpression(parenthesized) => expr = &parenthesized.expression,
            _ => return None,
        }
    }
}

fn type_target(
    semantic: &Semantic<'_>,
    mut ty: &TSType<'_>,
    bindings: &Bindings,
) -> Option<Target> {
    loop {
        match ty {
            TSType::TSUnionType(union) => {
                let mut concrete = union.types.iter().filter(|ty| {
                    !matches!(ty, TSType::TSNullKeyword(_) | TSType::TSUndefinedKeyword(_))
                });
                ty = concrete.next()?;
                if concrete.next().is_some() {
                    return None;
                }
            }
            TSType::TSTypeReference(reference) => {
                if let TSTypeName::IdentifierReference(id) = &reference.type_name
                    && id.name == "Readonly"
                    && semantic
                        .scoping()
                        .get_reference(id.reference_id.get()?)
                        .symbol_id()
                        .is_none()
                    && let Some([inner]) = reference
                        .type_arguments
                        .as_ref()
                        .map(|args| args.params.as_slice())
                {
                    ty = inner;
                    continue;
                }
                let mut name = &reference.type_name;
                let mut members = Vec::new();
                while let TSTypeName::QualifiedName(qualified) = name {
                    members.push(qualified.right.name.to_string());
                    name = &qualified.left;
                }
                let TSTypeName::IdentifierReference(id) = name else {
                    return None;
                };
                return qualified_target(semantic, id, members, bindings);
            }
            _ => return None,
        }
    }
}
