use super::*;
use crate::store::MemoryStore;
use sace_model::Contract;
use std::path::Path;

fn symbol(id: &str, language: &str, body: &str, surface: &str) -> SymbolVersion {
    let mut symbol = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: language.into(),
        kind: "declaration".into(),
        display_name: id.into(),
        namespace: "both".into(),
        container_id: String::new(),
        parent_id: None,
        visibility: "public".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(language, surface),
        refs: BTreeSet::new(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    symbol.rehash();
    symbol
}

fn add(snapshot: &mut Snapshot, path: &str, mut symbols: Vec<SymbolVersion>) {
    let language = symbols
        .first()
        .map_or("typescript", |symbol| &symbol.language);
    let mut container = Container::new(path, language, "module", path, false);
    for symbol in &mut symbols {
        symbol.container_id = path.into();
        symbol.rehash();
        container.members.push(symbol.symbol_id.clone());
    }
    container.rehash();
    Capsule { container, symbols }.insert(snapshot);
}

fn relink(snapshot: &mut Snapshot) {
    crate::cross_lang::link_all_contract_edges(snapshot);
    snapshot.compute_id();
}

fn assert_link(snapshot: &Snapshot, from: &str, to: &str) {
    assert!(
        snapshot.symbols[from].refs.contains(&DependencyEdge {
            to: to.into(),
            kind: EdgeKind::CrossLangContract,
        }),
        "missing link from {from} to {to}"
    );
}

#[test]
fn previously_unresolved_consumers_and_retired_providers_match_fresh_import() {
    let mut baseline = Snapshot::default();
    add(
        &mut baseline,
        "src/consumer.ts",
        vec![
            symbol(
                "imports",
                "typescript",
                "import styles from './view.module.css';",
                "",
            ),
            symbol(
                "view",
                "typescript",
                "export const view = () => styles.selected;",
                "",
            ),
            symbol(
                "fetch",
                "typescript",
                "export const request = () => fetch('/api/orders/7');",
                "",
            ),
            symbol(
                "type",
                "typescript",
                "export interface Order {\n// @sace-contract Order consumer\n id: number;\n}",
                "export interface Order",
            ),
        ],
    );
    let mut html = symbol("template", "html", "<new-panel></new-panel>", "");
    html.refs = BTreeSet::from([
        DependencyEdge {
            to: "ng-selector:new-panel".into(),
            kind: EdgeKind::Unresolved,
        },
        DependencyEdge {
            to: "ng-member:src/consumer.html:ready".into(),
            kind: EdgeKind::Unresolved,
        },
    ]);
    add(&mut baseline, "src/consumer.html", vec![html]);
    add(
        &mut baseline,
        "src/unrelated.rs",
        vec![symbol(
            "unrelated",
            "rust",
            "pub fn unrelated() -> bool { true }",
            "",
        )],
    );
    relink(&mut baseline);

    let mut partial = Snapshot::default();
    add(
        &mut partial,
        "src/view.module.css",
        vec![symbol(
            "style",
            "css",
            ".selected { color: blue; }",
            "class .selected",
        )],
    );
    add(
        &mut partial,
        "src/routes.py",
        vec![symbol(
            "route",
            "python",
            "def order(): pass",
            "GET /api/orders/{id} -> order",
        )],
    );
    add(
        &mut partial,
        "src/models.ts",
        vec![symbol(
            "producer",
            "typescript",
            "export interface Order {\n// @sace-contract Order producer\n id: number;\n}",
            "export interface Order",
        )],
    );
    let mut child = symbol("ready", "typescript", "ready() {}", "");
    child.parent_id = Some("panel".into());
    add(
        &mut partial,
        "src/panel.ts",
        vec![
            symbol(
                "panel",
                "typescript",
                "@Component({ selector: 'new-panel', templateUrl: './consumer.html' })\nexport class Panel {}",
                "class Panel",
            ),
            child,
        ],
    );

    let mut expected = baseline.clone();
    expected.containers.extend(partial.containers.clone());
    expected.symbols.extend(partial.symbols.clone());
    relink(&mut expected);
    assert_link(&expected, "template", "panel");
    assert_link(&expected, "template", "ready");
    assert_link(&expected, "type", "producer");
    assert_link(&expected, "fetch", "route");
    assert_link(&expected, "view", "style");

    let mut store = MemoryStore::default();
    let base = store.put_snapshot(baseline.clone()).unwrap();
    let changed = partial.containers.keys().cloned().collect();
    let target_path_exists: crate::PinnedSourceLookup = std::sync::Arc::new(|_| true);
    let input = IndexedImport {
        store: &store,
        base_snapshot: &base,
        baseline: &|| Err("bridge capture must use the store".into()),
        target_root: Path::new("."),
        target_path_exists: &target_path_exists,
        before_source: "from",
        target_source: "target",
        changed_paths: &changed,
        removed_paths: &BTreeSet::new(),
        replaced_container_ids: &BTreeSet::new(),
        aliases: &BTreeMap::new(),
        excluded_bridge_languages: &BTreeSet::new(),
        trace: None,
    };
    let mut cache = relink_indexed(&input, &mut partial).unwrap().unwrap();
    let delta = cache.pop().unwrap();
    let cold = cache.pop().unwrap();
    assert!(cold.parent_source.is_none());
    assert_eq!(cold.source.as_deref(), Some("from"));
    assert_eq!(delta.parent_source.as_deref(), Some("from"));
    assert!(!cold.entries.contains_key("src/unrelated.rs"));
    baseline.containers.extend(partial.containers);
    baseline.symbols.extend(partial.symbols);
    assert_eq!(baseline.symbols, expected.symbols);

    let mut bytes: BTreeMap<_, _> = cold
        .entries
        .into_iter()
        .map(|(id, entry)| (id, entry.unwrap()))
        .collect();
    for (id, entry) in delta.entries {
        match entry {
            Some(entry) => {
                bytes.insert(id, entry);
            }
            None => {
                bytes.remove(&id);
            }
        }
    }
    let mut warm = read_capsules(bytes).unwrap();
    // An intervening link-stable commit can inherit the bridge cache. Re-linking
    // after removing the stylesheet must publish current source, not cached bodies.
    let view = expected.symbols.get_mut("view").unwrap();
    view.body = "export const view = () => (styles.selected);".into();
    view.source_line = Some(17);
    view.rehash();
    let mut after_delete = Snapshot::default();
    let removed = BTreeSet::from([
        "src/panel.ts".to_string(),
        "src/view.module.css".to_string(),
    ]);
    let load = |ids: &BTreeSet<ContainerId>| {
        let mut loaded = Snapshot::default();
        for id in ids {
            Capsule::from_snapshot(&expected, &expected.containers[id]).insert(&mut loaded);
        }
        Ok(loaded)
    };
    update_view(
        &mut warm,
        &mut after_delete,
        &removed,
        &bridges::builtin_rules(),
        load,
    )
    .unwrap();
    for id in &removed {
        for symbol in expected.containers.remove(id).unwrap().members {
            expected.symbols.remove(&symbol);
        }
    }
    relink(&mut expected);
    assert_eq!(
        after_delete.symbols["template"],
        expected.symbols["template"]
    );
    assert_eq!(after_delete.symbols["view"], expected.symbols["view"]);
    assert!(!after_delete.symbols.contains_key("unrelated"));
}

#[test]
fn custom_rule_changes_decline_before_reading_the_cached_bridge_index() {
    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(Snapshot::default()).unwrap();
    let target_path_exists: crate::PinnedSourceLookup = std::sync::Arc::new(|_| true);
    let input = IndexedImport {
        store: &store,
        base_snapshot: &snapshot,
        baseline: &|| Err("bridge capture must use the store".into()),
        target_root: Path::new("."),
        target_path_exists: &target_path_exists,
        before_source: "from",
        target_source: "target",
        changed_paths: &BTreeSet::from([bridges::RULES_PATH.to_owned()]),
        removed_paths: &BTreeSet::new(),
        replaced_container_ids: &BTreeSet::new(),
        aliases: &BTreeMap::new(),
        excluded_bridge_languages: &BTreeSet::new(),
        trace: None,
    };
    assert!(
        relink_indexed(&input, &mut Snapshot::default())
            .unwrap()
            .is_none()
    );
}

#[test]
fn overlay_documents_are_excluded_from_linking_and_have_a_distinct_cache() {
    let mut baseline = Snapshot::default();
    add(
        &mut baseline,
        "doc.md",
        vec![symbol(
            "example",
            "markdown",
            "// @sace-contract Example producer",
            "",
        )],
    );
    let mut partial = Snapshot::default();
    add(
        &mut partial,
        "src/model.ts",
        vec![symbol(
            "model",
            "typescript",
            "export interface Example {\n// @sace-contract Example consumer\n id: number;\n}",
            "export interface Example",
        )],
    );
    let mut direct = partial.clone();
    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(baseline).unwrap();
    let changed = BTreeSet::from(["src/model.ts".to_owned()]);
    let excluded = BTreeSet::from(["markdown".to_owned()]);
    let target_path_exists: crate::PinnedSourceLookup = std::sync::Arc::new(|_| true);
    let input = IndexedImport {
        store: &store,
        base_snapshot: &snapshot,
        baseline: &|| Err("bridge capture must use the store".into()),
        target_root: Path::new("."),
        target_path_exists: &target_path_exists,
        before_source: "from",
        target_source: "target",
        changed_paths: &changed,
        removed_paths: &BTreeSet::new(),
        replaced_container_ids: &BTreeSet::new(),
        aliases: &BTreeMap::new(),
        excluded_bridge_languages: &excluded,
        trace: None,
    };
    let overlay_cache = relink_indexed(&input, &mut partial).unwrap().unwrap();
    assert!(overlay_cache[0].entries.is_empty());
    assert!(partial.symbols["model"].refs.is_empty());

    let direct_cache = relink_indexed(
        &IndexedImport {
            excluded_bridge_languages: &BTreeSet::new(),
            ..input
        },
        &mut direct,
    )
    .unwrap()
    .unwrap();
    assert_ne!(overlay_cache[0].adapter, direct_cache[0].adapter);
    assert_link(&direct, "model", "example");
}

#[test]
fn cache_payload_is_independent_of_commit_provenance_and_native_edges() {
    let mut snapshot = Snapshot::default();
    let path = "src/caller.ts";
    add(
        &mut snapshot,
        path,
        vec![symbol("fetch", "typescript", "fetch('/items')", "")],
    );
    let first = encode_capsule(&snapshot, &snapshot.containers[path]).unwrap();
    let symbol = snapshot.symbols.get_mut("fetch").unwrap();
    symbol.body_commit = "body-commit".to_owned();
    symbol.meta_commit = "meta-commit".to_owned();
    symbol.last_commit = "last-commit".to_owned();
    symbol.sym_ver = 2;
    symbol.source_line = Some(34);
    symbol.refs.insert(DependencyEdge {
        to: "helper".to_owned(),
        kind: EdgeKind::Calls,
    });
    symbol.rehash();
    let container = snapshot.containers.get_mut(path).unwrap();
    container.order_ver = 4;
    container.rehash();
    let second = encode_capsule(&snapshot, &snapshot.containers[path]).unwrap();
    assert_eq!(first, second);
}

#[test]
fn stylesheet_capture_keeps_only_anchor_classes_and_contract_bodies() {
    let mut baseline = Snapshot::default();
    let path = "src/view.module.css";
    let mut later = symbol("a-later", "css", "body { color: blue; }", "");
    later.order_rank = 12;
    let mut anchor = symbol("z-anchor", "css", "@charset 'UTF-8';", "");
    anchor.order_rank = 2;
    let mut class = symbol(
        "class",
        "css",
        ".selected { color: red; }",
        "class .selected",
    );
    class.order_rank = 18;
    let contract_body = "/* @sace-contract Style producer */\n:root { --color: red; }";
    let mut producer = symbol("producer", "css", contract_body, "");
    producer.order_rank = 24;
    add(&mut baseline, path, vec![later, anchor, class, producer]);
    relink(&mut baseline);

    let mut store = MemoryStore::default();
    let snapshot = store.put_snapshot(baseline.clone()).unwrap();
    let rules = bridges::builtin_rules();
    let mut view = capture_baseline(&store, &snapshot, &rules, &BTreeSet::new()).unwrap();
    assert_eq!(view.symbols.len(), 3);
    assert!(!view.symbols.contains_key("a-later"));
    assert!(view.symbols["z-anchor"].body.is_empty());
    assert!(view.symbols["class"].body.is_empty());
    assert_eq!(view.symbols["producer"].body, contract_body);

    let mut partial = Snapshot::default();
    add(
        &mut partial,
        "src/consumer.ts",
        vec![
            symbol(
                "side-effect",
                "typescript",
                "import './view.module.css';",
                "",
            ),
            symbol(
                "imports",
                "typescript",
                "import styles from './view.module.css';",
                "",
            ),
            symbol(
                "view",
                "typescript",
                "export const view = () => styles.selected;",
                "",
            ),
            symbol(
                "contract",
                "typescript",
                "// @sace-contract Style consumer\ninterface Style {}",
                "",
            ),
        ],
    );
    update_view(&mut view, &mut partial, &BTreeSet::new(), &rules, |_| {
        Err("adding stylesheet consumers must not reload provider bodies".into())
    })
    .unwrap();
    assert_link(&partial, "side-effect", "z-anchor");
    assert_link(&partial, "view", "class");
    assert_link(&partial, "contract", "producer");
}

#[test]
fn symbol_only_updates_rehydrate_their_siblings_and_never_restore_deleted_files() {
    let mut baseline = Snapshot::default();
    add(
        &mut baseline,
        "src/view.ts",
        vec![
            symbol(
                "imports",
                "typescript",
                "import styles from './view.module.css';",
                "",
            ),
            symbol("view", "typescript", "const view = styles.active;", ""),
        ],
    );
    let mut updated = baseline.symbols["view"].clone();
    updated.body = "const view = styles.inactive;".to_owned();
    updated.rehash();
    let mut partial = Snapshot::default();
    partial
        .symbols
        .insert(updated.symbol_id.clone(), updated.clone());
    let removed = BTreeSet::from(["src/view.ts".to_owned()]);
    assert!(
        complete_partial(
            &mut partial,
            &removed,
            |_| Err("unexpected read".to_owned())
        )
        .unwrap_err()
        .contains("omitted replacement container")
    );
    complete_partial(&mut partial, &BTreeSet::new(), |ids| {
        assert_eq!(ids, &removed);
        Ok(baseline.clone())
    })
    .unwrap();
    assert_eq!(partial.symbols["view"], updated);
    assert!(assets::has_script_stylesheet_imports(
        &partial,
        "src/view.ts"
    ));
}
