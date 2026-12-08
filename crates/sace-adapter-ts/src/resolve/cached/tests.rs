use super::*;
use crate::TsAdapter;
use sace_engine::LanguageAdapter;
use std::fs;

fn cached_links(facts: &Cached) -> Linked {
    facts
        .values()
        .flat_map(|module| module.linked.iter())
        .map(|(id, refs)| (id.clone(), refs.clone()))
        .collect()
}

fn full_links(snapshot: &Snapshot) -> Linked {
    snapshot
        .live_symbols()
        .filter(|(_, symbol)| !symbol.refs.is_empty())
        .map(|(id, symbol)| (id.clone(), symbol.refs.clone()))
        .collect()
}

fn serialize(facts: &Cached) -> Result<BTreeMap<String, Vec<u8>>, serde_json::Error> {
    facts
        .iter()
        .map(|(path, module)| Ok((path.clone(), serde_json::to_vec(module)?)))
        .collect()
}

#[test]
fn serialized_facts_relink_missing_exports_and_interface_dispatch()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = sace_host::ScratchDir::new("cached-ts-link")?;
    let root = directory.path();
    let paths = [
        (
            "caller.ts",
            "import { Provider, missing } from './barrel';\nexport const run = (p: Provider) => [p.run(), missing()];",
        ),
        ("barrel.ts", "export * from './api';"),
        (
            "api.ts",
            "export interface Provider { run(): number; }\nexport type Alias = Provider;",
        ),
        (
            "provider.ts",
            "import { Alias } from './api';\nexport class Engine implements Alias { run() { return 1; } }",
        ),
        (
            "arity.ts",
            "import { Unknown } from './missing';\nexport function apply(x: Unknown) { return x.invoke(1); }",
        ),
    ];
    for (path, body) in paths {
        fs::write(root.join(path), body)?;
    }
    let adapter = TsAdapter::default();
    let before = adapter.import_repo(&root.to_string_lossy())?;
    let mut facts = scan(root, paths.into_iter().map(|(path, _)| path.to_owned()))?;
    link(
        root,
        None,
        &BTreeMap::new(),
        None,
        &mut facts,
        None,
        |_, _, _, _| Ok(()),
    )?;
    assert_eq!(cached_links(&facts), full_links(&before));

    let (mut facts, _) = deserialize(serialize(&facts)?)?;
    fs::write(
        root.join("api.ts"),
        "export interface Provider { run(): number; }\nexport type Alias = Provider;\nexport function missing() { return 2; }",
    )?;
    fs::write(
        root.join("provider.ts"),
        "export class Engine { run() { return 1; } }",
    )?;
    facts.extend(scan(root, ["api.ts".into(), "provider.ts".into()])?);
    let mut relinked = BTreeSet::new();
    link(
        root,
        None,
        &BTreeMap::new(),
        None,
        &mut facts,
        None,
        |path, _, before, after| {
            if before != after {
                relinked.insert(path.to_owned());
            }
            Ok(())
        },
    )?;
    let after = adapter.import_repo(&root.to_string_lossy())?;
    assert_ne!(full_links(&before), full_links(&after));
    assert!(relinked.contains("caller.ts"));
    assert_eq!(cached_links(&facts), full_links(&after));
    Ok(())
}

#[test]
fn cached_modules_re_resolve_workspace_config_and_aliases() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = sace_host::ScratchDir::new("cached-ts-alias")?;
    let root = directory.path();
    let paths = [
        ("first.ts", "export function value() { return 1; }"),
        ("second.ts", "export function value() { return 2; }"),
        (
            "caller.ts",
            "import { value as a } from '@target';\nimport { value as b } from './link';\nexport const run = () => [a(), b()];",
        ),
    ];
    for (path, body) in paths {
        fs::write(root.join(path), body)?;
    }
    let adapter = TsAdapter::default();
    let mut facts = scan(root, paths.into_iter().map(|(path, _)| path.to_owned()))?;
    for (config_target, alias_target) in [("first.ts", "second.ts"), ("second.ts", "first.ts")] {
        fs::write(
            root.join("tsconfig.json"),
            format!(
                r#"{{"compilerOptions":{{"baseUrl":".","paths":{{"@target":["./{config_target}"]}}}}}}"#
            ),
        )?;
        let aliases = BTreeMap::from([("link.ts".into(), alias_target.as_bytes().to_vec())]);
        let full = with_source_aliases(SourceAliases::new(aliases.clone()), || {
            adapter.import_repo(&root.to_string_lossy())
        })?;
        link(
            root,
            None,
            &aliases,
            None,
            &mut facts,
            None,
            |_, _, _, _| Ok(()),
        )?;
        assert_eq!(cached_links(&facts), full_links(&full));
    }
    Ok(())
}

#[test]
fn replay_follows_barrel_importers_and_checks_negative_resolution_probes()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = sace_host::ScratchDir::new("cached-ts-reverse")?;
    let root = directory.path();
    let paths = [
        (
            "caller.ts",
            "import { missing } from './barrel'; export const run = () => missing();",
        ),
        ("barrel.ts", "export * from './provider';"),
        ("provider.js", "export function value() { return 1; }"),
        ("independent.ts", "export function run() { return 2; }"),
    ];
    for (path, body) in paths {
        fs::write(root.join(path), body)?;
    }
    let aliases = BTreeMap::new();
    let mut facts = scan(root, paths.into_iter().map(|(path, _)| path.to_owned()))?;
    let observed = link(
        root,
        None,
        &aliases,
        None,
        &mut facts,
        None,
        |_, _, _, _| Ok(()),
    )?;
    let state = ResolverState {
        aliases_hash: sace_model::content_hash(&aliases),
        hierarchy: observed.hierarchy,
        inputs: Some(observed.inputs),
        hierarchy_inputs: observed.hierarchy_inputs,
    };
    fs::write(
        root.join("provider.js"),
        "export function missing() { return 1; }",
    )?;
    let changed_paths = BTreeSet::from(["provider.js".into(), "unrelated.schema.json".into()]);
    let empty = BTreeSet::new();
    let pin: PinnedSourceLookup = Arc::new(|_| true);
    let input = IndexedImport {
        store: &sace_engine::MemoryStore::new(),
        base_snapshot: "baseline",
        baseline: &|| Err("the previous facts are already loaded".into()),
        target_root: root,
        target_path_exists: &pin,
        before_source: "before",
        target_source: "target",
        changed_paths: &changed_paths,
        removed_paths: &empty,
        replaced_container_ids: &empty,
        aliases: &aliases,
        excluded_bridge_languages: &empty,
        trace: None,
    };
    let updated = scan(root, ["provider.js".into()])?;
    let scope = relink_scope(
        &input,
        &state,
        &state.aliases_hash,
        &facts,
        &updated,
        &empty,
    )
    .ok_or("provider change should have an exact reverse scope")?;
    assert_eq!(
        scope.files,
        BTreeSet::from(["provider.js".into(), "barrel.ts".into(), "caller.ts".into()])
    );

    fs::write(
        root.join("provider.ts"),
        "export function missing() { return 3; }",
    )?;
    let shadowing = scan(root, ["provider.ts".into()])?;
    assert!(
        relink_scope(
            &input,
            &state,
            &state.aliases_hash,
            &facts,
            &shadowing,
            &empty
        )
        .is_none()
    );
    fs::remove_file(root.join("provider.ts"))?;

    facts.extend(updated);
    link(
        root,
        None,
        &aliases,
        Some(pin),
        &mut facts,
        Some((state.hierarchy, &scope)),
        |_, _, _, _| Ok(()),
    )?;
    let expected = TsAdapter::default().import_repo(&root.to_string_lossy())?;
    assert_eq!(cached_links(&facts), full_links(&expected));
    Ok(())
}

#[test]
fn hierarchy_replay_keeps_unrelated_modules_out_of_dispatch()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = sace_host::ScratchDir::new("cached-ts-hierarchy")?;
    let root = directory.path();
    let paths = [
        ("api.ts", "export interface Provider { run(): number; }"),
        (
            "alternate.ts",
            "export interface Alternate { run(): number; }",
        ),
        ("barrel.ts", "export { Provider } from './api';"),
        (
            "caller.ts",
            "import { Provider } from './barrel'; export function invoke(p: Provider) { return p.run(); }",
        ),
        (
            "alternate-caller.ts",
            "import { Alternate } from './alternate'; export function invoke(p: Alternate) { return p.run(); }",
        ),
        (
            "impl.ts",
            "import { Provider } from './api'; export class Engine implements Provider {}",
        ),
        (
            "unrelated.ts",
            "export interface Other { run(): number; } export class OtherEngine implements Other { run() { return 2; } }",
        ),
    ];
    for (path, body) in paths {
        fs::write(root.join(path), body)?;
    }
    let adapter = TsAdapter::default();
    let mut facts = scan(root, paths.into_iter().map(|(path, _)| path.to_owned()))?;
    let aliases = BTreeMap::new();
    let mut observed = link(
        root,
        None,
        &aliases,
        None,
        &mut facts,
        None,
        |_, _, _, _| Ok(()),
    )?;
    assert_eq!(
        cached_links(&facts),
        full_links(&adapter.import_repo(&root.to_string_lossy())?)
    );

    let changed_paths = BTreeSet::from(["impl.ts".into()]);
    let empty = BTreeSet::new();
    let pin: PinnedSourceLookup = Arc::new(|_| true);
    let input = IndexedImport {
        store: &sace_engine::MemoryStore::new(),
        base_snapshot: "baseline",
        baseline: &|| Err("the previous facts are already loaded".into()),
        target_root: root,
        target_path_exists: &pin,
        before_source: "before",
        target_source: "target",
        changed_paths: &changed_paths,
        removed_paths: &empty,
        replaced_container_ids: &empty,
        aliases: &aliases,
        excluded_bridge_languages: &empty,
        trace: None,
    };
    for (body, changed_callers) in [
        (
            "import { Provider } from './api'; export class Engine implements Provider { run() { return 1; } }",
            &["caller.ts"][..],
        ),
        (
            "import { Alternate } from './alternate'; export class Engine implements Alternate { run() { return 1; } }",
            &["caller.ts", "alternate-caller.ts"][..],
        ),
        (
            "export class Engine { run() { return 1; } }",
            &["alternate-caller.ts"][..],
        ),
    ] {
        let before: Vec<_> = changed_callers
            .iter()
            .map(|path| facts[*path].linked.clone())
            .collect();
        fs::write(root.join("impl.ts"), body)?;
        let updated = scan(root, ["impl.ts".into()])?;
        let state = ResolverState {
            aliases_hash: sace_model::content_hash(&aliases),
            hierarchy: observed.hierarchy,
            inputs: Some(observed.inputs),
            hierarchy_inputs: observed.hierarchy_inputs,
        };
        let scope = relink_scope(
            &input,
            &state,
            &state.aliases_hash,
            &facts,
            &updated,
            &empty,
        )
        .ok_or("a hierarchy change should not replay every module")?;
        assert!(scope.hierarchy_change.is_some());

        facts.extend(updated);
        let mut replayed = BTreeSet::new();
        observed = link(
            root,
            None,
            &aliases,
            Some(Arc::clone(&pin)),
            &mut facts,
            Some((state.hierarchy, &scope)),
            |path, _, _, _| {
                replayed.insert(path.to_owned());
                Ok(())
            },
        )?;
        if let Some(inputs) = state.inputs {
            observed.inputs.extend(inputs);
        }
        for (path, prior) in changed_callers.iter().zip(before) {
            assert!(replayed.contains(*path));
            assert_ne!(
                prior, facts[*path].linked,
                "dispatch should change for {path}"
            );
        }
        assert!(!replayed.contains("unrelated.ts"));
        assert!(observed.replayed_locally);
        assert_eq!(observed.replay_files, replayed.len());
        assert_eq!(
            cached_links(&facts),
            full_links(&adapter.import_repo(&root.to_string_lossy())?)
        );
    }
    Ok(())
}
