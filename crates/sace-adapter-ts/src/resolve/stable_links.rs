use crate::LANGUAGE;
use crate::project::{build_file_with_map, project, source_type};
use sace_engine::bridges::{self, Role, Rule};
use sace_engine::cross_lang::{self, http};
use sace_model::{Container, Snapshot, SymbolVersion};
use std::sync::Arc;

use super::prepared::analyze_prepared;
use super::semantic::Module;

/// Keep the baseline's resolved edges when the changed modules expose and use the same graph
/// inputs. The caller supplies the exact baseline and ensures the workspace resolution inputs
/// and file set are unchanged. Only the changed files need projected source in memory.
pub(crate) fn preserve_import_links(
    previous: &Snapshot,
    partial: &mut Snapshot,
) -> Result<bool, String> {
    if partial.containers.is_empty()
        || previous
            .containers
            .values()
            .any(|container| container.path_meta == bridges::RULES_PATH)
    {
        return Ok(false);
    }
    let rules = bridges::builtin_rules();
    for (id, after) in &partial.containers {
        let Some(before) = previous.containers.get(id) else {
            return Ok(false);
        };
        if before.language != LANGUAGE
            || !sace_engine::slice::container_meta_eq(before, after)
            || before.ordering_sensitive != after.ordering_sensitive
            || before.members != after.members
            || !same_members(previous, partial, before, &rules)
        {
            return Ok(false);
        }
        match (module(previous, before)?, module(partial, after)?) {
            (Some(before), Some(after)) if !before.fatal_parse_error && before == after => {}
            _ => return Ok(false),
        }
    }
    if partial
        .symbols
        .keys()
        .any(|id| !previous.symbols.contains_key(id))
    {
        return Ok(false);
    }
    for (id, symbol) in &mut partial.symbols {
        if let Some(before) = previous.symbols.get(id) {
            symbol.refs.clone_from(&before.refs);
            symbol.contract.clone_from(&before.contract);
            symbol.rehash();
        }
    }
    partial.compute_id();
    Ok(true)
}

fn same_members(
    previous: &Snapshot,
    partial: &Snapshot,
    container: &Container,
    rules: &[Rule],
) -> bool {
    let stylesheet_sensitive = [previous, partial].iter().any(|snapshot| {
        cross_lang::has_script_stylesheet_imports(snapshot, &container.container_id)
    });
    container.members.iter().all(|id| {
        let (Some(before), Some(after)) = (previous.symbols.get(id), partial.symbols.get(id))
        else {
            return false;
        };
        before.alive
            && after.alive
            && before.language == after.language
            && before.kind == after.kind
            && before.namespace == after.namespace
            && before.container_id == after.container_id
            && before.parent_id == after.parent_id
            && before.display_name == after.display_name
            && before.visibility == after.visibility
            && before.order_rank == after.order_rank
            && before.doc == after.doc
            && cross_lang::strip_schema_suffix(&before.contract)
                == cross_lang::strip_schema_suffix(&after.contract)
            && (before.body == after.body
                || (!stylesheet_sensitive && same_body_boundaries(before, after, rules)))
    })
}

fn same_body_boundaries(before: &SymbolVersion, after: &SymbolVersion, rules: &[Rule]) -> bool {
    if [before, after]
        .iter()
        .any(|symbol| symbol.body.contains('@') || symbol.doc.contains(cross_lang::DIRECTIVE))
    {
        return false;
    }
    let old_facts = bridges::facts(before, rules);
    let new_facts = bridges::facts(after, rules);
    // Provider lookup can use a body substring to select candidates even when the facts match.
    !old_facts.iter().any(|fact| fact.role == Role::Provides)
        && old_facts == new_facts
        && http::consumer_endpoints(before) == http::consumer_endpoints(after)
}

fn module(snapshot: &Snapshot, container: &Container) -> Result<Option<Arc<Module>>, String> {
    let path = &container.path_meta;
    let Some(source_type) = source_type(path) else {
        return Ok(None);
    };
    let projected = project(snapshot, &container.container_id)?;
    let Some(source) = projected.files.get(path) else {
        return Ok(None);
    };
    let built = build_file_with_map(path, source, source_type);
    if built.container.members != container.members {
        return Ok(None);
    }
    analyze_prepared(
        path,
        source,
        built.maps,
        built.import_uses,
        built.fatal_error,
        built.has_statements,
        built.has_children,
    )
    .map(|prepared| Some(prepared.module))
}

#[cfg(test)]
mod tests {
    use super::preserve_import_links;
    use crate::TsAdapter;
    use sace_engine::LanguageAdapter;
    use sace_model::{Container, EdgeKind, Snapshot};
    use std::collections::BTreeMap;

    const ORIGINAL: &str = "
import { factor, other } from './dep';
function scaled(n: number): number { return factor(n) * 2; }
export function compute(n: number): number { return scaled(n); }
";

    #[test]
    fn unchanged_graph_inputs_preserve_cross_file_edges_for_body_edit()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = sace_host::ScratchDir::new("ts-link-passthrough")?;
        std::fs::write(
            workspace.path().join("dep.ts"),
            "export function factor(n: number): number { return n; }\nexport function other(n: number): number { return n + 1; }\n",
        )?;
        std::fs::write(workspace.path().join("main.ts"), ORIGINAL)?;
        let adapter = TsAdapter::default();
        let root = workspace.path().to_string_lossy();
        let baseline = adapter.import_repo(&root)?;
        std::fs::write(
            workspace.path().join("main.ts"),
            ORIGINAL.replace("* 2", "* 3 + 1"),
        )?;
        let mut partial = adapter.import_files(&root, &["main.ts".into()])?;
        let fresh = adapter.import_repo(&root)?;
        let Some(scaled) = fresh
            .symbols
            .values()
            .find(|symbol| symbol.display_name == "scaled")
        else {
            return Err("missing scaled".into());
        };
        assert!(scaled.refs.iter().any(|edge| edge.kind == EdgeKind::Calls));
        assert_ne!(partial.symbols[&scaled.symbol_id].refs, scaled.refs);
        let previous = Snapshot::from_maps(
            baseline
                .symbols
                .into_iter()
                .filter(|(_, symbol)| partial.containers.contains_key(&symbol.container_id))
                .collect(),
            baseline
                .containers
                .into_iter()
                .filter(|(id, _)| partial.containers.contains_key(id))
                .collect(),
        );
        assert!(preserve_import_links(&previous, &mut partial)?);
        for (id, symbol) in &partial.symbols {
            assert_eq!(
                symbol.refs, fresh.symbols[id].refs,
                "{}",
                symbol.display_name
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_changes_to_resolution_inputs_without_mutating_partial()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = sace_host::ScratchDir::new("ts-link-invalidation")?;
        let adapter = TsAdapter::default();
        let root = workspace.path().to_string_lossy();
        let path = workspace.path().join("main.ts");
        std::fs::write(&path, ORIGINAL)?;
        let previous = adapter.import_repo(&root)?;
        for source in [
            ORIGINAL.replace("factor(n)", "other(n)"),
            ORIGINAL.replace("function scaled", "export function scaled"),
        ] {
            std::fs::write(&path, source)?;
            let mut partial = adapter.import_files(&root, &["main.ts".into()])?;
            let unchanged = partial.clone();
            assert!(!preserve_import_links(&previous, &mut partial)?);
            assert_eq!(partial, unchanged);
        }
        let config = Container::new("config", "config", "document", "tsconfig.json", false);
        let mut partial =
            Snapshot::from_maps(BTreeMap::new(), BTreeMap::from([("config".into(), config)]));
        assert!(!preserve_import_links(&previous, &mut partial)?);
        Ok(())
    }

    #[test]
    fn rejects_cross_language_endpoint_change_with_identical_native_inputs()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = sace_host::ScratchDir::new("ts-link-http-invalidation")?;
        let adapter = TsAdapter::default();
        let root = workspace.path().to_string_lossy();
        let path = workspace.path().join("main.ts");
        std::fs::write(
            &path,
            "function load(): void { void fetch('/api/before'); }",
        )?;
        let previous = adapter.import_repo(&root)?;
        std::fs::write(&path, "function load(): void { void fetch('/api/after'); }")?;
        let mut partial = adapter.import_files(&root, &["main.ts".into()])?;
        assert!(!preserve_import_links(&previous, &mut partial)?);
        Ok(())
    }
}
