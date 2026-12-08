mod commonjs;
mod dynamic;
pub(super) mod interfaces;
mod receivers;

use std::collections::{BTreeMap, BTreeSet};

use oxc_allocator::Allocator;
use oxc_ast::{
    AstKind,
    ast::{
        ChainElement, ExportDefaultDeclarationKind, Expression, ImportDeclaration,
        ImportDeclarationSpecifier, Statement,
    },
};
use oxc_parser::Parser;
use oxc_semantic::{NodeId, Semantic, SemanticBuilder, SymbolId as BindingId};
use oxc_span::{GetSpan, SourceType, Span};
use sace_model::{EdgeKind, SymbolId, SymbolMapEntry};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct Request {
    pub(super) specifier: String,
    /// Empty for a namespace. Subsequent names navigate static members of that namespace.
    pub(super) names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) enum Target {
    Symbol(SymbolId),
    Import(Request),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) struct Usage {
    pub(super) members: Vec<String>,
    pub(super) access: MemberAccess,
    pub(super) target: Target,
    pub(super) kind: EdgeKind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(super) enum MemberAccess {
    #[default]
    Static,
    StaticReceiver,
    Instance,
    Typed,
}

#[derive(Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Module {
    pub(super) fatal_parse_error: bool,
    pub(super) exports: BTreeMap<String, Target>,
    pub(super) stars: Vec<String>,
    pub(super) uses: BTreeMap<SymbolId, BTreeSet<Usage>>,
    pub(super) relations: interfaces::ModuleRelations,
    pub(super) unresolved_member_calls: BTreeMap<SymbolId, BTreeSet<(String, usize)>>,
    #[serde(with = "arity_rows")]
    pub(super) usage_call_arities: BTreeMap<SymbolId, MemberCallArities>,
}

/// Call-site metadata for a [`StaticMemberExpression`] call produced by [`reference_use_call`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MemberCallSite {
    pub(super) call_span: (u32, u32),
    pub(super) arity: usize,
}

fn symbol_at(maps: &[SymbolMapEntry], byte: u32) -> Option<&SymbolId> {
    let byte = byte as usize;
    let index = maps
        .partition_point(|entry| entry.start_byte <= byte)
        .checked_sub(1)?;
    let entry = &maps[index];
    (byte < entry.end_byte)
        .then_some(entry.symbol_id.as_ref())
        .flatten()
}

fn import_bindings(import: &ImportDeclaration<'_>, bindings: &mut BTreeMap<BindingId, Target>) {
    for specifier in import.specifiers.iter().flatten() {
        let (local, names) = match specifier {
            ImportDeclarationSpecifier::ImportSpecifier(s) => {
                (&s.local, vec![s.imported.name().to_string()])
            }
            ImportDeclarationSpecifier::ImportDefaultSpecifier(s) => {
                (&s.local, vec!["default".to_owned()])
            }
            ImportDeclarationSpecifier::ImportNamespaceSpecifier(s) => (&s.local, Vec::new()),
        };
        if let Some(binding) = local.symbol_id.get() {
            bindings.insert(
                binding,
                Target::Import(Request {
                    specifier: import.source.value.to_string(),
                    names,
                }),
            );
        }
    }
}

fn reference_target<'a>(
    semantic: &Semantic<'_>,
    id: &oxc_ast::ast::IdentifierReference<'_>,
    bindings: &'a BTreeMap<BindingId, Target>,
) -> Option<&'a Target> {
    let binding = semantic
        .scoping()
        .get_reference(id.reference_id.get()?)
        .symbol_id()?;
    bindings.get(&binding)
}

fn collect_exports(
    semantic: &Semantic<'_>,
    statements: &[Statement<'_>],
    maps: &[SymbolMapEntry],
    bindings: &BTreeMap<BindingId, Target>,
    module: &mut Module,
) {
    let declarations: BTreeMap<_, _> = semantic
        .scoping()
        .symbol_ids()
        .filter_map(|id| {
            let target = bindings.get(&id)?;
            matches!(target, Target::Symbol(_)).then_some((
                semantic.scoping().symbol_span(id).start,
                (semantic.scoping().symbol_name(id), target),
            ))
        })
        .collect();

    for statement in statements {
        commonjs::collect_cjs_exports(statement, semantic, maps, bindings, module);
        match statement {
            Statement::ExportDeclaration(export) => {
                for (_, (name, target)) in declarations.range(export.span.start..export.span.end) {
                    module.exports.insert(name.to_string(), (*target).clone());
                }
            }
            Statement::ExportDefaultDeclaration(export) => {
                let target = match &export.declaration {
                    ExportDefaultDeclarationKind::Identifier(id) => {
                        reference_target(semantic, id, bindings).cloned()
                    }
                    _ => symbol_at(maps, export.span.start)
                        .cloned()
                        .map(Target::Symbol),
                };
                if let Some(target) = target {
                    module.exports.insert("default".to_owned(), target);
                }
            }
            Statement::ExportNamedDeclaration(export) => {
                for specifier in &export.specifiers {
                    if let oxc_ast::ast::ModuleExportName::IdentifierReference(id) =
                        &specifier.local
                        && let Some(target) = reference_target(semantic, id, bindings)
                    {
                        module
                            .exports
                            .insert(specifier.exported.name().to_string(), target.clone());
                    }
                }
            }
            Statement::ExportFromDeclaration(export) => {
                for specifier in &export.specifiers {
                    let target = Target::Import(Request {
                        specifier: export.source.value.to_string(),
                        names: vec![specifier.local.name().to_string()],
                    });
                    module
                        .exports
                        .insert(specifier.exported.name().to_string(), target.clone());
                    record_module_use(
                        module,
                        symbol_at(maps, export.span.start),
                        target,
                        export.export_kind.is_type() || specifier.export_kind.is_type(),
                    );
                }
            }
            Statement::ExportAllDeclaration(export) => {
                let specifier = export.source.value.to_string();
                let target = Target::Import(Request {
                    specifier: specifier.clone(),
                    names: Vec::new(),
                });
                record_module_use(
                    module,
                    symbol_at(maps, export.span.start),
                    target.clone(),
                    export.export_kind.is_type(),
                );
                if let Some(name) = &export.exported {
                    module.exports.insert(name.name().to_string(), target);
                } else {
                    module.stars.push(specifier);
                }
            }
            Statement::ImportDeclaration(import) if import.specifiers.is_none() => {
                record_module_use(
                    module,
                    symbol_at(maps, import.span.start),
                    Target::Import(Request {
                        specifier: import.source.value.to_string(),
                        names: Vec::new(),
                    }),
                    false,
                );
            }
            _ => {}
        }
    }
}

pub(super) fn reference_use_call(
    semantic: &Semantic<'_>,
    node: NodeId,
    mut span: Span,
    target: Target,
    is_type: bool,
) -> (Usage, Option<MemberCallSite>) {
    let mut members = Vec::new();
    let mut kind = if is_type {
        EdgeKind::TypeRef
    } else {
        EdgeKind::References
    };
    let mut last_was_static_member = false;
    let mut call_site = None;
    for parent in semantic.nodes().ancestor_kinds(node) {
        match parent {
            AstKind::AwaitExpression(expr) if expr.argument.span() == span => {
                span = expr.span;
            }
            AstKind::ParenthesizedExpression(expr) if expr.expression.span() == span => {
                span = expr.span;
            }
            AstKind::StaticMemberExpression(member) if member.object.span() == span => {
                members.push(member.property.name.to_string());
                last_was_static_member = true;
                span = member.span;
            }
            AstKind::ComputedMemberExpression(member) if member.object.span() == span => {
                let Expression::StringLiteral(property) = &member.expression else {
                    break;
                };
                members.push(property.value.to_string());
                last_was_static_member = false;
                span = member.span;
            }
            AstKind::PrivateFieldExpression(member) if member.object.span() == span => {
                members.push(format!("#{}", member.field.name));
                last_was_static_member = false;
                span = member.span;
            }
            AstKind::JSXMemberExpression(member) if member.object.span() == span => {
                members.push(member.property.name.to_string());
                last_was_static_member = false;
                span = member.span;
            }
            AstKind::TSQualifiedName(name) if name.left.span() == span => {
                members.push(name.right.name.to_string());
                last_was_static_member = false;
                span = name.span;
            }
            AstKind::ChainExpression(chain) if chain.expression.span() == span => {
                span = chain.span;
            }
            AstKind::CallExpression(call) if call.callee.span() == span => {
                kind = EdgeKind::Calls;
                if last_was_static_member && !members.is_empty() {
                    call_site = Some(MemberCallSite {
                        call_span: (call.span.start, call.span.end),
                        arity: call.arguments.len(),
                    });
                }
                break;
            }
            AstKind::NewExpression(call) if call.callee.span() == span => {
                kind = EdgeKind::Calls;
                break;
            }
            AstKind::TaggedTemplateExpression(tag) if tag.tag.span() == span => {
                kind = EdgeKind::Calls;
                break;
            }
            _ => break,
        }
    }
    (
        Usage {
            target,
            kind,
            members,
            access: MemberAccess::Static,
        },
        call_site,
    )
}

fn unwrap_expr<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    loop {
        match expr {
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::ChainExpression(c) => match &c.expression {
                ChainElement::TSNonNullExpression(e) => expr = &e.expression,
                _ => return expr,
            },
            Expression::TSAsExpression(e) => expr = &e.expression,
            Expression::TSTypeAssertion(e) => expr = &e.expression,
            Expression::TSSatisfiesExpression(e) => expr = &e.expression,
            Expression::TSNonNullExpression(e) => expr = &e.expression,
            _ => return expr,
        }
    }
}

fn is_builtin_js_global(name: &str) -> bool {
    matches!(
        name,
        "Math"
            | "JSON"
            | "Object"
            | "Array"
            | "Promise"
            | "Number"
            | "String"
            | "Boolean"
            | "Symbol"
            | "Reflect"
            | "Intl"
            | "Date"
            | "Error"
            | "TypeError"
            | "RangeError"
            | "SyntaxError"
            | "ReferenceError"
            | "URIError"
            | "EvalError"
            | "AggregateError"
            | "Map"
            | "Set"
            | "WeakMap"
            | "WeakSet"
            | "RegExp"
            | "BigInt"
            | "Buffer"
            | "process"
            | "console"
            | "globalThis"
            | "window"
            | "self"
            | "document"
            | "navigator"
            | "crypto"
            | "URL"
            | "URLSearchParams"
            | "TextEncoder"
            | "TextDecoder"
            | "AbortController"
            | "Atomics"
            | "DataView"
            | "ArrayBuffer"
            | "SharedArrayBuffer"
            | "Uint8Array"
            | "Int8Array"
            | "Uint8ClampedArray"
            | "Int16Array"
            | "Uint16Array"
            | "Int32Array"
            | "Uint32Array"
            | "Float32Array"
            | "Float64Array"
            | "BigInt64Array"
            | "BigUint64Array"
            | "Proxy"
            | "Function"
            | "WebAssembly"
            | "FinalizationRegistry"
            | "WeakRef"
            | "fetch"
            | "performance"
            | "queueMicrotask"
            | "structuredClone"
    )
}

fn is_noise_receiver(semantic: &Semantic<'_>, expr: &Expression<'_>, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    match unwrap_expr(expr) {
        Expression::StringLiteral(_)
        | Expression::TemplateLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BigIntLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::RegExpLiteral(_)
        | Expression::ArrayExpression(_)
        | Expression::ObjectExpression(_)
        | Expression::ImportExpression(_)
        | Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_) => true,
        Expression::Identifier(id) => {
            id.reference_id.get().is_some_and(|ref_id| {
                semantic
                    .scoping()
                    .get_reference(ref_id)
                    .symbol_id()
                    .is_none()
            }) && is_builtin_js_global(id.name.as_str())
        }
        Expression::CallExpression(call) => match unwrap_expr(&call.callee) {
            Expression::StaticMemberExpression(member) => {
                is_noise_receiver(semantic, &member.object, depth + 1)
            }
            Expression::ChainExpression(chain) => match &chain.expression {
                ChainElement::StaticMemberExpression(member) => {
                    is_noise_receiver(semantic, &member.object, depth + 1)
                }
                _ => false,
            },
            _ => false,
        },
        Expression::ChainExpression(chain) => match &chain.expression {
            ChainElement::CallExpression(call) => match unwrap_expr(&call.callee) {
                Expression::StaticMemberExpression(member) => {
                    is_noise_receiver(semantic, &member.object, depth + 1)
                }
                _ => false,
            },
            ChainElement::StaticMemberExpression(member) => {
                is_noise_receiver(semantic, &member.object, depth + 1)
            }
            _ => false,
        },
        _ => false,
    }
}

fn extract_static_member_call<'a>(
    semantic: &Semantic<'_>,
    call: &'a oxc_ast::ast::CallExpression<'a>,
) -> Option<(&'a str, usize)> {
    let (object, method) = match unwrap_expr(&call.callee) {
        Expression::StaticMemberExpression(member) => {
            (&member.object, member.property.name.as_str())
        }
        Expression::ChainExpression(chain) => match &chain.expression {
            ChainElement::StaticMemberExpression(member) => {
                (&member.object, member.property.name.as_str())
            }
            _ => return None,
        },
        _ => return None,
    };
    if is_noise_receiver(semantic, object, 0) {
        return None;
    }
    Some((method, call.arguments.len()))
}

pub(super) fn analyze_module(
    path: &str,
    source: &str,
    mut maps: Vec<SymbolMapEntry>,
) -> Result<Module, String> {
    maps.retain(|entry| entry.symbol_id.is_some());
    maps.sort_by_key(|entry| entry.start_byte);
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).map_err(|error| error.to_string())?;
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.fatal_error {
        return Ok(Module {
            fatal_parse_error: true,
            ..Module::default()
        });
    }
    let result = SemanticBuilder::new_compiler()
        .with_build_nodes(true)
        .build(&parsed.program);
    let semantic = &result.semantic;
    let scoping = semantic.scoping();
    let mut bindings: BTreeMap<_, _> = scoping
        .symbol_ids()
        .filter_map(|id| {
            if scoping.symbol_scope_id(id) != scoping.root_scope_id() {
                return None;
            }
            let owner = symbol_at(&maps, scoping.symbol_span(id).start)?;
            Some((id, Target::Symbol(owner.clone())))
        })
        .collect();
    for statement in &parsed.program.body {
        if let Statement::ImportDeclaration(import) = statement {
            import_bindings(import, &mut bindings);
        } else {
            commonjs::collect_require(statement, semantic, &mut bindings);
        }
    }

    let mut module = Module::default();
    collect_exports(
        semantic,
        &parsed.program.body,
        &maps,
        &bindings,
        &mut module,
    );
    interfaces::collect_relations(semantic, &maps, &bindings, &mut module);
    let mut receivers = receivers::Receivers::default();
    let mut resolved_call_spans: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut pending_member_calls: Vec<(SymbolId, (u32, u32), String, usize)> = Vec::new();
    for node in semantic.nodes().iter() {
        if let AstKind::ImportExpression(import) = node.kind() {
            dynamic::record(semantic, node, import, &maps, &bindings, &mut module);
            continue;
        }
        if let AstKind::CallExpression(call) = node.kind() {
            if let Some(owner) = symbol_at(&maps, call.span.start)
                && let Some((method, arity)) = extract_static_member_call(semantic, call)
            {
                pending_member_calls.push((
                    owner.clone(),
                    (call.span.start, call.span.end),
                    method.to_owned(),
                    arity,
                ));
            }
            continue;
        }
        let span = match node.kind() {
            AstKind::IdentifierReference(_) | AstKind::ThisExpression(_) | AstKind::Super(_) => {
                node.kind().span()
            }
            _ => continue,
        };
        let Some(owner) = symbol_at(&maps, span.start) else {
            continue;
        };
        if let Some((usage, call_site)) = receivers.usage(semantic, node, &maps, &bindings) {
            if let Some(site) = call_site {
                resolved_call_spans.insert(site.call_span);
                module
                    .usage_call_arities
                    .entry(owner.clone())
                    .or_default()
                    .entry((usage.target.clone(), usage.members.clone()))
                    .or_default()
                    .insert(site.arity);
            }
            module.uses.entry(owner.clone()).or_default().insert(usage);
        }
    }
    for (owner, call_span, method, arity) in pending_member_calls {
        if !resolved_call_spans.contains(&call_span) {
            module
                .unresolved_member_calls
                .entry(owner)
                .or_default()
                .insert((method, arity));
        }
    }
    Ok(module)
}

fn record_module_use(module: &mut Module, owner: Option<&SymbolId>, target: Target, is_type: bool) {
    if let Some(owner) = owner {
        let kind = if is_type {
            EdgeKind::TypeRef
        } else {
            EdgeKind::References
        };
        module.uses.entry(owner.clone()).or_default().insert(Usage {
            target,
            kind,
            members: Vec::new(),
            access: MemberAccess::Static,
        });
    }
}

pub(super) type MemberCallArities = BTreeMap<(Target, Vec<String>), BTreeSet<usize>>;

// JSON object keys cannot contain the (resolved target, member path) composite.
mod arity_rows {
    use super::{MemberCallArities, Target};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::{BTreeMap, BTreeSet};

    type ArityRows = BTreeMap<String, Vec<((Target, Vec<String>), BTreeSet<usize>)>>;

    pub(super) fn serialize<S: Serializer>(
        arities: &BTreeMap<String, MemberCallArities>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let rows: BTreeMap<_, Vec<_>> = arities
            .iter()
            .map(|(owner, sites)| (owner, sites.iter().collect()))
            .collect();
        rows.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<String, MemberCallArities>, D::Error> {
        let rows = ArityRows::deserialize(deserializer)?;
        Ok(rows
            .into_iter()
            .map(|(owner, sites)| (owner, sites.into_iter().collect()))
            .collect())
    }
}
