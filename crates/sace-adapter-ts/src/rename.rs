use std::collections::{BTreeMap, BTreeSet};

use oxc_allocator::Allocator;
use oxc_ast::{
    AstKind,
    ast::{BindingPattern, Statement},
};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder, SymbolId};
use oxc_span::{GetSpan, SourceType, Span};

fn is_identifier(name: &str) -> bool {
    let allocator = Allocator::default();
    let source = format!("let {name};");
    let parsed = Parser::new(&allocator, &source, SourceType::ts().with_module(true)).parse();
    let [Statement::VariableDeclaration(declaration)] = parsed.program.body.as_slice() else {
        return false;
    };
    let [variable] = declaration.declarations.as_slice() else {
        return false;
    };
    parsed.diagnostics.is_empty()
        && matches!(&variable.id, BindingPattern::BindingIdentifier(id)
            if id.name == name && id.span.start == 4 && id.span.end as usize == 4 + name.len())
}

fn renamed_bindings(
    semantic: &Semantic<'_>,
    old_name: &str,
    is_definition: bool,
) -> BTreeSet<SymbolId> {
    let scoping = semantic.scoping();
    semantic
        .nodes()
        .iter()
        .filter_map(|node| {
            let local = match node.kind() {
                AstKind::ImportSpecifier(specifier)
                    if specifier.imported.span() == specifier.local.span =>
                {
                    &specifier.local
                }
                AstKind::ImportDefaultSpecifier(specifier) => &specifier.local,
                AstKind::ImportNamespaceSpecifier(specifier) => &specifier.local,
                AstKind::BindingIdentifier(binding) if is_definition => {
                    if matches!(
                        semantic.nodes().parent_kind(node.id()),
                        AstKind::ImportSpecifier(_)
                    ) {
                        return None;
                    }
                    binding
                }
                _ => return None,
            };
            let symbol = local.symbol_id.get()?;
            (local.name == old_name && scoping.symbol_scope_id(symbol) == scoping.root_scope_id())
                .then_some(symbol)
        })
        .collect()
}

fn rename_edits(
    semantic: &Semantic<'_>,
    old_name: &str,
    new_name: &str,
    is_definition: bool,
) -> Result<BTreeMap<(usize, usize), String>, String> {
    fn check_export_collision(
        specifiers: &[oxc_ast::ast::ExportSpecifier<'_>],
        specifier: &oxc_ast::ast::ExportSpecifier<'_>,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), String> {
        if specifier.local.span() == specifier.exported.span()
            && specifiers.iter().any(|other| {
                other.exported.span() != specifier.exported.span()
                    && other
                        .exported
                        .identifier_name()
                        .is_some_and(|name| name == new_name)
            })
        {
            return Err(format!(
                "Renaming {old_name} to {new_name} would create a duplicate export"
            ));
        }
        Ok(())
    }

    let bindings = renamed_bindings(semantic, old_name, is_definition);
    let scoping = semantic.scoping();
    let nodes = semantic.nodes();
    let mut edits = BTreeMap::new();
    let mut add = |span: Span, shorthand: bool| {
        let replacement = if shorthand {
            format!("{old_name}: {new_name}")
        } else {
            new_name.to_owned()
        };
        edits.insert((span.start as usize, span.end as usize), replacement);
    };
    for node in nodes.iter() {
        match node.kind() {
            AstKind::BindingIdentifier(id)
                if id.symbol_id.get().is_some_and(|id| bindings.contains(&id)) =>
            {
                let shorthand = nodes.ancestor_kinds(node.id()).take(2).any(|parent| {
                    matches!(parent, AstKind::BindingProperty(property)
                        if property.shorthand && property.key.span() == id.span)
                });
                add(id.span, shorthand);
            }
            AstKind::IdentifierReference(id) if id.name == old_name => {
                let Some(reference) = id.reference_id.get().map(|id| scoping.get_reference(id))
                else {
                    continue;
                };
                if reference
                    .symbol_id()
                    .is_some_and(|id| !bindings.contains(&id))
                {
                    continue;
                }
                if scoping
                    .find_binding(reference.scope_id(), new_name.into())
                    .is_some()
                {
                    return Err(format!(
                        "Renaming {old_name} to {new_name} would capture a reference"
                    ));
                }
                let shorthand = match nodes.parent_kind(node.id()) {
                    AstKind::ObjectProperty(property) => property.shorthand,
                    AstKind::AssignmentTargetPropertyIdentifier(property) => {
                        property.binding.span == id.span
                    }
                    _ => false,
                };
                add(id.span, shorthand);
            }
            AstKind::ImportSpecifier(specifier) => {
                if specifier
                    .imported
                    .identifier_name()
                    .is_some_and(|name| name == old_name)
                {
                    add(specifier.imported.span(), false);
                }
            }
            AstKind::ExportFromDeclaration(export) => {
                for specifier in &export.specifiers {
                    if specifier
                        .local
                        .identifier_name()
                        .is_some_and(|name| name == old_name)
                    {
                        check_export_collision(&export.specifiers, specifier, old_name, new_name)?;
                        add(specifier.local.span(), false);
                    }
                }
            }
            AstKind::ExportNamedDeclaration(export) => {
                for specifier in &export.specifiers {
                    let should_rename = match &specifier.local {
                        oxc_ast::ast::ModuleExportName::IdentifierReference(id)
                            if id.name == old_name =>
                        {
                            id.reference_id
                                .get()
                                .map(|ref_id| scoping.get_reference(ref_id))
                                .is_none_or(|reference| {
                                    reference
                                        .symbol_id()
                                        .is_none_or(|id| bindings.contains(&id))
                                })
                        }
                        oxc_ast::ast::ModuleExportName::IdentifierName(id)
                            if id.name == old_name =>
                        {
                            true
                        }
                        _ => false,
                    };
                    if should_rename {
                        check_export_collision(&export.specifiers, specifier, old_name, new_name)?;
                        add(specifier.local.span(), false);
                    }
                }
            }
            _ => {}
        }
    }
    if !bindings.is_empty()
        && scoping
            .get_binding(scoping.root_scope_id(), new_name.into())
            .is_some()
    {
        return Err(format!(
            "Renaming {old_name} to {new_name} would create a duplicate binding"
        ));
    }
    Ok(edits)
}

/// Rewrite references to the renamed symbol without changing shadowed locals or property keys.
pub(crate) fn rename_symbol_body(
    body: &str,
    old_name: &str,
    new_name: &str,
    is_definition: bool,
) -> Result<(String, usize), String> {
    type EditMap = BTreeMap<(usize, usize), String>;

    fn parse_and_collect_edits(
        source: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
        offset: usize,
        body_len: usize,
    ) -> Option<Result<EditMap, String>> {
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, source, SourceType::ts()).parse();
        let parsed = if parsed.diagnostics.is_empty() {
            parsed
        } else {
            Parser::new(&allocator, source, SourceType::tsx()).parse()
        };
        if !parsed.diagnostics.is_empty() {
            return None;
        }
        let result = SemanticBuilder::new_compiler()
            .with_build_nodes(true)
            .build(&parsed.program);
        let edits = match rename_edits(&result.semantic, old_name, new_name, is_definition) {
            Ok(edits) => edits,
            Err(error) => return Some(Err(error)),
        };
        let shifted = edits
            .into_iter()
            .filter_map(|((start, end), replacement)| {
                let start = start.checked_sub(offset)?;
                let end = end.checked_sub(offset)?;
                (end <= body_len).then_some(((start, end), replacement))
            })
            .collect();
        Some(Ok(shifted))
    }

    if old_name.is_empty() || old_name == new_name || !body.contains(old_name) {
        return Ok((body.to_owned(), 0));
    }
    if !is_identifier(new_name) {
        return Err(format!("{new_name} is not a valid TypeScript identifier"));
    }

    let edits = if let Some(result) =
        parse_and_collect_edits(body, old_name, new_name, is_definition, 0, body.len())
    {
        result?
    } else {
        let method_prefix = "class __Sace {\n";
        let method_wrapped = format!("{method_prefix}{body}\n}}");
        if let Some(result) = parse_and_collect_edits(
            &method_wrapped,
            old_name,
            new_name,
            is_definition,
            method_prefix.len(),
            body.len(),
        ) {
            result?
        } else {
            let binding_prefix = "let ";
            let binding_wrapped = format!("{binding_prefix}{body};");
            if let Some(result) = parse_and_collect_edits(
                &binding_wrapped,
                old_name,
                new_name,
                is_definition,
                binding_prefix.len(),
                body.len(),
            ) {
                result?
            } else {
                return Err("Cannot rename a TypeScript body with syntax errors".to_owned());
            }
        }
    };
    let count = edits.len();
    let mut rewritten = body.to_owned();
    for ((start, end), replacement) in edits.into_iter().rev() {
        rewritten.replace_range(start..end, &replacement);
    }
    Ok((rewritten, count))
}

#[cfg(test)]
mod tests {
    use super::rename_symbol_body;

    #[test]
    fn renames_only_the_target_binding_and_preserves_shorthand_keys() -> Result<(), String> {
        let body = "function old() {\n  const inner = (old: number) => ({ old });\n  return [old(), { old }, obj.old, 'old'];\n}";
        let expected = "function next() {\n  const inner = (old: number) => ({ old });\n  return [next(), { old: next }, obj.old, 'old'];\n}";
        assert_eq!(
            rename_symbol_body(body, "old", "next", true)?,
            (expected.to_owned(), 3)
        );
        Ok(())
    }

    #[test]
    fn renames_external_references_but_preserves_caller_locals_and_import_aliases()
    -> Result<(), String> {
        let body = "import { old as alias } from './dep';\nconst call = (old: number) => old;\nexport const result = <div>{old()}{alias()}</div>;";
        let expected = "import { next as alias } from './dep';\nconst call = (old: number) => old;\nexport const result = <div>{next()}{alias()}</div>;";
        assert_eq!(
            rename_symbol_body(body, "old", "next", false)?,
            (expected.to_owned(), 2)
        );
        assert!(
            rename_symbol_body("const f = (next: number) => old();", "old", "next", false).is_err()
        );
        Ok(())
    }

    #[test]
    fn renames_standalone_imports_and_reexports_with_collision_checks() -> Result<(), String> {
        for (input, expected, count) in [
            (
                "import { makeLabel } from './labels';",
                "import { formatLabel } from './labels';",
                1,
            ),
            (
                "import { makeLabel as lbl } from './labels';",
                "import { formatLabel as lbl } from './labels';",
                1,
            ),
            (
                "import { other as makeLabel } from './labels';",
                "import { other as makeLabel } from './labels';",
                0,
            ),
            (
                "import type { makeLabel } from './labels';",
                "import type { formatLabel } from './labels';",
                1,
            ),
            (
                "import { a, type makeLabel, b } from './labels';",
                "import { a, type formatLabel, b } from './labels';",
                1,
            ),
            (
                "import { a, makeLabel, b } from './labels';",
                "import { a, formatLabel, b } from './labels';",
                1,
            ),
            (
                "import { a, makeLabel as lbl, formatLabel } from './labels';",
                "import { a, formatLabel as lbl, formatLabel } from './labels';",
                1,
            ),
            (
                "import makeLabel from './labels';",
                "import formatLabel from './labels';",
                1,
            ),
            (
                "export { makeLabel } from './labels';",
                "export { formatLabel } from './labels';",
                1,
            ),
            (
                "export { makeLabel as pubLabel } from './labels';",
                "export { formatLabel as pubLabel } from './labels';",
                1,
            ),
            (
                "export { other as makeLabel } from './labels';",
                "export { other as makeLabel } from './labels';",
                0,
            ),
            (
                "export type { makeLabel } from './labels';",
                "export type { formatLabel } from './labels';",
                1,
            ),
            ("export { makeLabel };", "export { formatLabel };", 1),
            (
                "export { makeLabel as pubLabel };",
                "export { formatLabel as pubLabel };",
                1,
            ),
            (
                "export type { makeLabel };",
                "export type { formatLabel };",
                1,
            ),
            (
                "export { makeLabel as pubLabel, formatLabel } from './labels';",
                "export { formatLabel as pubLabel, formatLabel } from './labels';",
                1,
            ),
            (
                "greet(name: string): string { return makeLabel(name); }",
                "greet(name: string): string { return formatLabel(name); }",
                1,
            ),
            (
                "greet(makeLabel: string): string { return makeLabel; }",
                "greet(makeLabel: string): string { return makeLabel; }",
                0,
            ),
        ] {
            assert_eq!(
                rename_symbol_body(input, "makeLabel", "formatLabel", false)?,
                (expected.to_owned(), count),
                "{input}"
            );
        }
        for colliding in [
            "import { a, makeLabel, formatLabel } from './labels';",
            "import { a, makeLabel, other as formatLabel } from './labels';",
            "export { makeLabel, formatLabel } from './labels';",
            "export { makeLabel, other as formatLabel } from './labels';",
            "export { makeLabel, formatLabel };",
        ] {
            assert!(
                rename_symbol_body(colliding, "makeLabel", "formatLabel", false).is_err(),
                "{colliding}"
            );
        }
        Ok(())
    }
}
