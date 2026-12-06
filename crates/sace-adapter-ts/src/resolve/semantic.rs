mod commonjs;
mod dynamic;
pub(super) mod interfaces;
mod receivers;

use std::collections::{BTreeMap, BTreeSet};

use oxc_allocator::Allocator;
use oxc_ast::{
    AstKind,
    ast::{
        ExportDefaultDeclarationKind, Expression, ImportDeclaration, ImportDeclarationSpecifier,
        Statement,
    },
};
use oxc_parser::Parser;
use oxc_semantic::{NodeId, Semantic, SemanticBuilder, SymbolId as BindingId};
use oxc_span::{GetSpan, SourceType, Span};
use sace_model::{EdgeKind, SymbolId, SymbolMapEntry};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Request {
    pub(super) specifier: String,
    /// Empty for a namespace. Subsequent names navigate static members of that namespace.
    pub(super) names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Target {
    Symbol(SymbolId),
    Import(Request),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Usage {
    pub(super) members: Vec<String>,
    pub(super) access: MemberAccess,
    pub(super) target: Target,
    pub(super) kind: EdgeKind,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum MemberAccess {
    #[default]
    Static,
    StaticReceiver,
    Instance,
    Typed,
}

#[derive(Default)]
pub(super) struct Module {
    pub(super) fatal_parse_error: bool,
    pub(super) exports: BTreeMap<String, Target>,
    pub(super) stars: Vec<String>,
    pub(super) uses: BTreeMap<SymbolId, BTreeSet<Usage>>,
    pub(super) relations: interfaces::ModuleRelations,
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

fn reference_use(
    semantic: &Semantic<'_>,
    node: NodeId,
    mut span: Span,
    target: Target,
    is_type: bool,
) -> Usage {
    let mut members = Vec::new();
    let mut kind = if is_type {
        EdgeKind::TypeRef
    } else {
        EdgeKind::References
    };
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
                span = member.span;
            }
            AstKind::ComputedMemberExpression(member) if member.object.span() == span => {
                let Expression::StringLiteral(property) = &member.expression else {
                    break;
                };
                members.push(property.value.to_string());
                span = member.span;
            }
            AstKind::PrivateFieldExpression(member) if member.object.span() == span => {
                members.push(format!("#{}", member.field.name));
                span = member.span;
            }
            AstKind::JSXMemberExpression(member) if member.object.span() == span => {
                members.push(member.property.name.to_string());
                span = member.span;
            }
            AstKind::TSQualifiedName(name) if name.left.span() == span => {
                members.push(name.right.name.to_string());
                span = name.span;
            }
            AstKind::ChainExpression(chain) if chain.expression.span() == span => {
                span = chain.span;
            }
            AstKind::CallExpression(call) if call.callee.span() == span => {
                kind = EdgeKind::Calls;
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
    Usage {
        target,
        kind,
        members,
        access: MemberAccess::Static,
    }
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
    for node in semantic.nodes().iter() {
        if let AstKind::ImportExpression(import) = node.kind() {
            dynamic::record(semantic, node, import, &maps, &bindings, &mut module);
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
        if let Some(usage) = receivers.usage(semantic, node, &maps, &bindings) {
            module.uses.entry(owner.clone()).or_default().insert(usage);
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
