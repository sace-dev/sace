//! Receiver hints tied to Oxc's lexical bindings and class nodes.

use std::collections::BTreeMap;

use oxc_ast::{
    AstKind,
    ast::{
        Class, ClassElement, Expression, IdentifierReference, MethodDefinitionKind, PropertyKey,
        TSType, TSTypeName,
    },
};
use oxc_semantic::{AstNode, NodeId, Semantic};
use oxc_span::GetSpan;
use sace_model::SymbolMapEntry;

use super::{BindingId, MemberAccess, Target, Usage, reference_target, reference_use, symbol_at};

type Bindings = BTreeMap<BindingId, Target>;

#[derive(Default)]
pub(super) struct Receivers {
    locals: BTreeMap<BindingId, Option<Target>>,
    fields: BTreeMap<NodeId, BTreeMap<(bool, String), Target>>,
}

impl Receivers {
    pub(super) fn usage(
        &mut self,
        semantic: &Semantic<'_>,
        node: &AstNode<'_>,
        maps: &[SymbolMapEntry],
        bindings: &Bindings,
    ) -> Option<Usage> {
        match node.kind() {
            AstKind::IdentifierReference(id) => {
                let reference = semantic.scoping().get_reference(id.reference_id.get()?);
                if !reference.flags().is_type()
                    && let Some(binding) = reference.symbol_id()
                    && let Some(target) = self
                        .locals
                        .entry(binding)
                        .or_insert_with(|| local_target(semantic, binding, bindings))
                {
                    let mut usage =
                        reference_use(semantic, node.id(), id.span, target.clone(), false);
                    if !usage.members.is_empty() {
                        usage.access = MemberAccess::Typed;
                        return Some(usage);
                    }
                }
                let target = reference_target(semantic, id, bindings)?;
                Some(reference_use(
                    semantic,
                    node.id(),
                    id.span,
                    target.clone(),
                    reference.flags().is_type(),
                ))
            }
            AstKind::ThisExpression(_) | AstKind::Super(_) => {
                let (class_node, class, is_static) = enclosing_class(semantic, node.id())?;
                let is_super = matches!(node.kind(), AstKind::Super(_));
                let target = if is_super {
                    expression_target(semantic, &class.heritage.as_ref()?.expression, bindings)?
                } else {
                    Target::Symbol(symbol_at(maps, class.span.start)?.clone())
                };
                let mut usage =
                    reference_use(semantic, node.id(), node.kind().span(), target, false);
                let first = usage.members.first()?;
                if !is_super
                    && usage.members.len() > 1
                    && let Some(target) = self
                        .fields
                        .entry(class_node)
                        .or_insert_with(|| fields(semantic, class, bindings))
                        .get(&(is_static, first.clone()))
                {
                    usage.target = target.clone();
                    usage.members.remove(0);
                    usage.access = MemberAccess::Typed;
                } else {
                    usage.access = if is_static {
                        MemberAccess::StaticReceiver
                    } else {
                        MemberAccess::Instance
                    };
                }
                Some(usage)
            }
            _ => None,
        }
    }
}

fn local_target(semantic: &Semantic<'_>, id: BindingId, bindings: &Bindings) -> Option<Target> {
    let scoping = semantic.scoping();
    let annotation = match semantic.nodes().kind(scoping.symbol_declaration(id)) {
        AstKind::FormalParameter(param) if param.pattern.get_binding_identifier().is_some() => {
            param.type_annotation.as_ref()?
        }
        AstKind::VariableDeclarator(var) if var.id.get_binding_identifier().is_some() => {
            if let Some(annotation) = &var.type_annotation {
                annotation
            } else if let Some(Expression::NewExpression(init)) = &var.init
                && !scoping.symbol_is_mutated(id)
            {
                return expression_target(semantic, &init.callee, bindings);
            } else {
                return None;
            }
        }
        _ => return None,
    };
    type_target(semantic, &annotation.type_annotation, bindings)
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
                let name = match &property.key {
                    PropertyKey::PrivateIdentifier(key) => Some(format!("#{}", key.name)),
                    PropertyKey::StringLiteral(key) => Some(key.value.to_string()),
                    key if !property.computed => {
                        key.static_name().map(std::borrow::Cow::into_owned)
                    }
                    _ => None,
                };
                if let Some(name) = name
                    && let Some(annotation) = &property.type_annotation
                    && let Some(target) =
                        type_target(semantic, &annotation.type_annotation, bindings)
                {
                    fields.insert((property.r#static, name), target);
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
