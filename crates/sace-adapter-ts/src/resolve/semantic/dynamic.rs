//! Resolve static dynamic imports and React lazy loaders through the normal export index.

use super::{BindingId, Module, Request, Target, reference_target, reference_use_call, symbol_at};
use oxc_ast::{
    AstKind,
    ast::{Argument, BindingPattern, Expression, ImportExpression, ObjectPropertyKind},
};
use oxc_semantic::{AstNode, Semantic};
use oxc_span::GetSpan;
use sace_model::SymbolMapEntry;
use std::collections::BTreeMap;

pub(super) fn record(
    semantic: &Semantic<'_>,
    node: &AstNode<'_>,
    import: &ImportExpression<'_>,
    maps: &[SymbolMapEntry],
    bindings: &BTreeMap<BindingId, Target>,
    module: &mut Module,
) {
    let Expression::StringLiteral(source) = &import.source else {
        return;
    };
    let Some(owner) = symbol_at(maps, import.span.start) else {
        return;
    };
    let (mut usage, _) = reference_use_call(
        semantic,
        node.id(),
        import.span,
        Target::Import(Request {
            specifier: source.value.to_string(),
            names: Vec::new(),
        }),
        false,
    );
    if matches!(
        usage.members.first().map(String::as_str),
        Some("then" | "catch" | "finally")
    ) {
        // These members belong to the import promise, not to the loaded module.
        usage.members = then_export(semantic, node, import).into_iter().collect();
        usage.kind = sace_model::EdgeKind::References;
    } else if usage.members.is_empty() && is_lazy_default(semantic, node, import, bindings) {
        usage.members.push("default".into());
    }
    module.uses.entry(owner.clone()).or_default().insert(usage);
}

fn then_export(
    semantic: &Semantic<'_>,
    node: &AstNode<'_>,
    import: &ImportExpression<'_>,
) -> Option<String> {
    let mut parents = semantic.nodes().ancestor_kinds(node.id());
    let AstKind::StaticMemberExpression(member) = parents.next()? else {
        return None;
    };
    if member.object.span() != import.span || member.property.name != "then" {
        return None;
    }
    let AstKind::CallExpression(call) = parents.next()? else {
        return None;
    };
    if call.callee.span() != member.span {
        return None;
    }
    let Argument::ArrowFunctionExpression(callback) = call.arguments.first()? else {
        return None;
    };
    let BindingPattern::BindingIdentifier(parameter) = &callback.params.items.first()?.pattern
    else {
        return None;
    };
    let expression = callback.body.as_expression()?.get_inner_expression();
    let selected = if let Expression::ObjectExpression(object) = expression {
        object.properties.iter().find_map(|property| {
            let ObjectPropertyKind::ObjectProperty(property) = property else {
                return None;
            };
            (property.key.static_name().as_deref() == Some("default")).then_some(&property.value)
        })?
    } else {
        expression
    };
    let member = selected.get_inner_expression().as_member_expression()?;
    let Expression::Identifier(object) = member.object().get_inner_expression() else {
        return None;
    };
    let binding = semantic
        .scoping()
        .get_reference(object.reference_id.get()?)
        .symbol_id()?;
    if binding != parameter.symbol_id.get()? {
        return None;
    }
    member.static_property_name().map(str::to_string)
}

fn is_lazy_default(
    semantic: &Semantic<'_>,
    node: &AstNode<'_>,
    import: &ImportExpression<'_>,
    bindings: &BTreeMap<BindingId, Target>,
) -> bool {
    let mut parents = semantic.nodes().ancestor_kinds(node.id());
    let Some(AstKind::ArrowFunctionExpression(arrow)) = parents.next() else {
        return false;
    };
    if arrow.body.span() != import.span {
        return false;
    }
    let Some(AstKind::CallExpression(call)) = parents.next() else {
        return false;
    };
    if call
        .arguments
        .first()
        .is_none_or(|arg| arg.span() != arrow.span)
    {
        return false;
    }
    match call.callee.get_inner_expression() {
        Expression::Identifier(identifier) => reference_target(semantic, identifier, bindings)
            .is_some_and(|target| matches!(target, Target::Import(request) if request.specifier == "react" && request.names == ["lazy"])),
        Expression::StaticMemberExpression(member) if member.property.name == "lazy" => {
            matches!(member.object.get_inner_expression(), Expression::Identifier(identifier)
                if reference_target(semantic, identifier, bindings).is_some_and(|target|
                    matches!(target, Target::Import(request) if request.specifier == "react"
                        && (request.names.is_empty() || request.names == ["default"]))))
        }
        _ => false,
    }
}
