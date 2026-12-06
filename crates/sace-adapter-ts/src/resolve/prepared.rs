//! Prepared-source import analysis for TypeScript / JavaScript.
//!
//! Analyzes already-loaded source text directly with the exact symbol byte map computed during
//! extraction, avoiding container re-projection and stored-class re-parsing during repository
//! import.

use std::collections::BTreeMap;
use std::sync::Arc;

use sace_host::parallel_map;
use sace_model::SymbolMapEntry;

use super::semantic::{Module, analyze_module};
use super::{Index, Lookup, class_members};

/// Pre-analyzed semantic module produced from loaded file text during extraction.
pub(crate) struct PreparedModule {
    pub(super) module: Arc<Module>,
    pub(super) has_children: bool,
}

/// Analyze one already-loaded source directly without re-projecting its container.
pub(crate) fn analyze_prepared(
    path: &str,
    source: &str,
    maps: Vec<SymbolMapEntry>,
    import_uses: Vec<(
        sace_model::SymbolId,
        Vec<crate::extract::ImportSpecifierUse>,
    )>,
    fatal_error: bool,
    has_statements: bool,
    has_children: bool,
) -> Result<PreparedModule, String> {
    let mut module = if fatal_error {
        Module {
            fatal_parse_error: true,
            ..Module::default()
        }
    } else if !has_statements {
        Module::default()
    } else {
        analyze_module(path, source, maps)?
    };
    if !module.fatal_parse_error {
        for (symbol_id, uses) in import_uses {
            let entry = module.uses.entry(symbol_id).or_default();
            for item in uses {
                let kind = if item.is_type {
                    sace_model::EdgeKind::TypeRef
                } else {
                    sace_model::EdgeKind::References
                };
                entry.insert(super::semantic::Usage {
                    target: super::semantic::Target::Import(super::semantic::Request {
                        specifier: item.specifier,
                        names: item.names,
                    }),
                    kind,
                    members: Vec::new(),
                    access: super::semantic::MemberAccess::Static,
                });
            }
        }
    }
    Ok(PreparedModule {
        module: Arc::new(module),
        has_children,
    })
}

/// Populate `index.lookup` from pre-analyzed modules, computing class-member indexes only for
/// containers that have child symbols.
pub(super) fn install_prepared(
    index: &mut Index<'_>,
    prepared: Vec<(String, PreparedModule)>,
) -> Result<(), String> {
    let mut modules = BTreeMap::new();
    let mut containers_with_children = Vec::new();
    for (relative, entry) in prepared {
        let full = index.root.join(&relative);
        if entry.has_children
            && let Some(&container_id) = index.paths.get(&full)
        {
            containers_with_children.push(container_id.as_str());
        }
        modules.insert(full, entry.module);
    }
    let snapshot = index.snapshot;
    let built_members = parallel_map(&containers_with_children, |&container_id| {
        (container_id, class_members(snapshot, container_id))
    })?;
    let mut members = BTreeMap::new();
    for (container_id, class_members) in built_members {
        if !class_members.is_empty() {
            members.insert(container_id, class_members);
        }
    }
    index.lookup = Lookup::Prepared { members, modules };
    Ok(())
}

#[cfg(test)]
mod tests {
    use sace_model::Snapshot;
    use std::collections::BTreeMap;

    #[test]
    fn prepared_maps_match_projected_maps() -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            (
                "classes.ts",
                "/** Doc */\r\nexport class Box<T> {\r\n  prop = 1;\r\n  /** First */\r\n  a(): number { return this.prop; }\r\n  b(): number { return this.a(); }\r\n  tail = 2;\r\n}\r\n",
            ),
            (
                "bindings.ts",
                "export const a = 1, /* note */ b = a + 1, c = b + 1;\n",
            ),
            ("empty.ts", "// only comments\n"),
            ("broken.tsx", "export const x = <div"),
        ];
        for (path, text) in cases {
            let st = crate::project::source_type(path).ok_or("source_type")?;
            let built = crate::project::build_file_with_map(path, text, st);
            let cid = built.container.container_id.clone();
            let snapshot = Snapshot::from_maps(
                built
                    .symbols
                    .into_iter()
                    .map(|symbol| (symbol.symbol_id.clone(), symbol))
                    .collect(),
                BTreeMap::from([(cid.clone(), built.container)]),
            );
            let projected = crate::project::project(&snapshot, &cid)?;
            assert_eq!(projected.files[path], text, "{path}");
            let expected: Vec<_> = projected.maps[path]
                .iter()
                .filter(|entry| entry.symbol_id.is_some())
                .map(|entry| (entry.start_byte, entry.end_byte, entry.symbol_id.clone()))
                .collect();
            let actual: Vec<_> = built
                .maps
                .iter()
                .map(|entry| (entry.start_byte, entry.end_byte, entry.symbol_id.clone()))
                .collect();
            assert_eq!(actual, expected, "{path}");
        }
        Ok(())
    }
}
