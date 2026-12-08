use std::collections::BTreeMap;

use sace_engine::CompatClass;
use sace_model::{
    Container, Contract, DependencyEdge, EdgeKind, ProjectedContainer, Snapshot, SymbolMapEntry,
    SymbolVersion,
};

use super::{classify_compat, impacted, link_snapshot, symbol_edges};

#[derive(Default)]
struct Fixture {
    snapshot: Snapshot,
    projected: BTreeMap<String, ProjectedContainer>,
}

impl Fixture {
    fn add(&mut self, path: &str, imports: &str, declarations: &[(&str, &str)]) {
        let language = if std::path::Path::new(path)
            .extension()
            .is_some_and(|ext| ext == "json")
        {
            "config"
        } else {
            crate::LANGUAGE
        };
        let mut container = Container::new(path, language, "module", path, true);
        let mut source = imports.to_owned();
        let mut entries = Vec::new();
        for (rank, (name, body)) in declarations.iter().enumerate() {
            let start_byte = source.len();
            source.push_str(body);
            source.push('\n');
            let symbol_id = (*name).to_owned();
            entries.push(SymbolMapEntry {
                start_byte,
                end_byte: source.len(),
                symbol_id: Some(symbol_id.clone()),
                line_offset: 0,
            });
            container.members.push(symbol_id.clone());
            self.snapshot.symbols.insert(
                symbol_id.clone(),
                SymbolVersion {
                    symbol_id,
                    alive: true,
                    language: language.to_owned(),
                    kind: "function".to_owned(),
                    display_name: (*name).to_owned(),
                    namespace: "value".to_owned(),
                    container_id: path.to_owned(),
                    parent_id: None,
                    visibility: "exported".to_owned(),
                    body: (*body).to_owned(),
                    doc: String::new(),
                    contract: Contract::new(language, *name),
                    refs: std::collections::BTreeSet::new(),
                    order_rank: rank as u64,
                    body_hash: String::new(),
                    version_hash: String::new(),
                    body_commit: String::new(),
                    meta_commit: String::new(),
                    last_commit: String::new(),
                    sym_ver: 0,
                    source_line: None,
                },
            );
        }
        self.snapshot.containers.insert(path.to_owned(), container);
        self.projected.insert(
            path.to_owned(),
            ProjectedContainer {
                files: BTreeMap::from([(path.to_owned(), source)]),
                maps: BTreeMap::from([(path.to_owned(), entries)]),
            },
        );
    }

    fn link(&mut self) -> Result<(), String> {
        let projected = &self.projected;
        link_snapshot(&mut self.snapshot, None, None, &|_, id| {
            projected
                .get(id)
                .cloned()
                .ok_or_else(|| format!("Missing fixture {id}"))
        })
    }

    fn assert_edges(&self, from: &str, expected: &[(&str, EdgeKind)]) {
        let actual = &self.snapshot.symbols[from].refs;
        let expected = expected
            .iter()
            .map(|(to, kind)| DependencyEdge {
                to: (*to).to_owned(),
                kind: kind.clone(),
            })
            .collect();
        assert_eq!(actual, &expected, "{from}");
    }
}

#[test]
fn resolves_relative_calls_named_and_star_barrels_with_shadowing() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "src/dep.ts",
        "",
        &[
            ("origin", "export function origin() {}"),
            ("callback", "export function callback() {}"),
        ],
    );
    fixture.add(
        "src/barrel.ts",
        "export * from './loop';\nexport { origin as via, callback } from './dep.js';\n",
        &[],
    );
    fixture.add("src/loop.ts", "export * from './barrel';\n", &[]);
    fixture.add(
        "src/main.ts",
        "import { via, callback } from './loop';\n",
        &[
            ("caller", "export function caller() { ((via))(callback); }"),
            (
                "shadow",
                "export function shadow(via: () => void) { via(); }",
            ),
            ("local", "export function local() { caller(); }"),
        ],
    );
    fixture.link()?;
    fixture.assert_edges(
        "caller",
        &[
            ("origin", EdgeKind::Calls),
            ("callback", EdgeKind::References),
        ],
    );
    fixture.assert_edges("shadow", &[]);
    fixture.assert_edges("local", &[("caller", EdgeKind::Calls)]);
    // One batch over symbols of interleaved containers returns each symbol's own edges, in order.
    let ids = ["caller", "shadow", "local", "origin", "caller"];
    let symbols: Vec<_> = ids
        .iter()
        .map(|id| &fixture.snapshot.symbols[*id])
        .collect();
    let edges = symbol_edges(&fixture.snapshot, &symbols, None, None, &|_, id| {
        fixture
            .projected
            .get(id)
            .cloned()
            .ok_or_else(|| format!("Missing fixture {id}"))
    });
    assert_eq!(edges.len(), ids.len());
    for (symbol, edges) in symbols.iter().zip(edges) {
        assert_eq!(edges?, symbol.refs, "{}", symbol.symbol_id);
    }
    Ok(())
}

#[test]
fn resolves_tsconfig_paths_base_url_and_package_exports() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "tsconfig.json",
        r#"{"compilerOptions":{"baseUrl":"./src","paths":{"@core/*":["core/*"]}}}"#,
        &[],
    );
    fixture.add(
        "package.json",
        r#"{"name":"fixture","exports":{"./public":{"import":"./src/core/dep.js"}}}"#,
        &[],
    );
    fixture.add(
        "src/core/dep.ts",
        "",
        &[
            ("work", "export function work() {}"),
            ("Input", "export interface Input {}"),
        ],
    );
    fixture.add("src/main.ts", "import * as ns from '@core/dep';\nimport { work as base } from 'core/dep';\nimport { work as pkg } from 'fixture/public';\n", &[
        ("viaPaths", "export function viaPaths(value: ns.Input) { ns.work(value); }"),
        ("viaBase", "export function viaBase() { base(); }"),
        ("viaPackage", "export function viaPackage() { pkg(); }"),
    ]);
    fixture.link()?;
    fixture.assert_edges(
        "viaPaths",
        &[("work", EdgeKind::Calls), ("Input", EdgeKind::TypeRef)],
    );
    fixture.assert_edges("viaBase", &[("work", EdgeKind::Calls)]);
    fixture.assert_edges("viaPackage", &[("work", EdgeKind::Calls)]);
    Ok(())
}

#[test]
fn classifies_contracts_and_reports_live_direct_impact() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "main.ts",
        "",
        &[
            ("target", "export function target() {}"),
            ("caller", "export function caller() { target(); }"),
            ("indirect", "export function indirect() { caller(); }"),
            ("child", "export function child() {}"),
            ("unresolved", "export function unresolved() {}"),
            ("dead", "export function dead() { target(); }"),
        ],
    );
    fixture.link()?;
    let target = String::from("target");
    if let Some(child) = fixture.snapshot.symbols.get_mut("child") {
        child.parent_id = Some(target.clone());
    }
    if let Some(unresolved) = fixture.snapshot.symbols.get_mut("unresolved") {
        unresolved.refs.insert(DependencyEdge {
            to: target.clone(),
            kind: EdgeKind::Unresolved,
        });
    }
    if let Some(dead) = fixture.snapshot.symbols.get_mut("dead") {
        dead.alive = false;
    }
    let expected = ["caller".to_owned(), "child".to_owned()]
        .into_iter()
        .collect();
    assert_eq!(impacted(&fixture.snapshot, &target), expected);
    let old = Contract::new(crate::LANGUAGE, "function target(): void");
    let new = Contract::new(crate::LANGUAGE, "function target(): number");
    assert!(matches!(
        classify_compat(&old, &old),
        CompatClass::Identical
    ));
    assert!(matches!(classify_compat(&old, &new), CompatClass::Breaking));
    Ok(())
}

#[test]
fn resolves_commonjs_exports_and_scoped_require() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "src/legacy.cjs",
        "",
        &[
            ("legacy", "function work() { return 42; }"),
            ("exports", "module.exports = { work };"),
        ],
    );
    fixture.add(
        "src/consumer.cjs",
        "const { work: local } = require('./legacy.cjs');\n",
        &[
            ("fromRequire", "function fromRequire() { return local(); }"),
            ("shadow", "function shadow(local) { return local(); }"),
        ],
    );
    fixture.link()?;
    fixture.assert_edges("fromRequire", &[("legacy", EdgeKind::Calls)]);
    fixture.assert_edges("shadow", &[]);
    Ok(())
}

#[test]
fn resolves_javascript_values_and_declaration_types_separately() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "src/dep.js",
        "",
        &[("implementation", "export function load() {}")],
    );
    fixture.add(
        "src/dep.d.ts",
        "",
        &[
            ("declaration", "export declare function load(): void;"),
            ("options", "export interface Options {}"),
        ],
    );
    fixture.add(
        "src/main.ts",
        "import { load, type Options } from './dep.js';\n",
        &[(
            "caller",
            "export function caller(opts: Options) { load(); }",
        )],
    );
    fixture.link()?;
    fixture.assert_edges(
        "caller",
        &[
            ("implementation", EdgeKind::Calls),
            ("options", EdgeKind::TypeRef),
        ],
    );
    Ok(())
}

#[test]
fn native_projection_and_symbol_edits_use_the_same_edges() -> Result<(), String> {
    use oxc_span::SourceType;

    let (dependency, declarations) = crate::project::build_file(
        "src/dependency.ts",
        "export function work() {}\n",
        SourceType::ts(),
    );
    let (caller, dependents) = crate::project::build_file(
        "src/caller.ts",
        "import { work } from './dependency';\nexport function run() { work(); }\n",
        SourceType::ts(),
    );
    let mut snapshot = Snapshot::from_maps(
        declarations
            .into_iter()
            .chain(dependents)
            .map(|symbol| (symbol.symbol_id.clone(), symbol))
            .collect(),
        [dependency, caller]
            .into_iter()
            .map(|container| (container.container_id.clone(), container))
            .collect(),
    );
    link_snapshot(&mut snapshot, None, None, &crate::project::project)?;
    let caller = snapshot
        .symbols
        .values_mut()
        .find(|symbol| symbol.display_name == "run")
        .ok_or("missing run symbol")?;
    assert_eq!(caller.refs.len(), 1);
    assert!(caller.refs.iter().any(|edge| edge.kind == EdgeKind::Calls));
    caller.body = caller.body.replace("work();", "return;");

    let id = caller.symbol_id.clone();
    let (refs, _) = sace_engine::LanguageAdapter::analyze_symbol(
        &crate::TsAdapter::default(),
        &snapshot,
        &snapshot.symbols[&id],
    )?;
    assert!(refs.is_empty());
    Ok(())
}

#[test]
fn links_command_style_class_method_calls() -> Result<(), String> {
    let reader = r"
export class OrdersDatabaseReader {
    protected conditionsFor() { this.#normalize(); }
    #normalize() {}
    getOrder() { this.conditionsFor(); }
    getOrders() { this['conditionsFor'](); }
    callback() { return this.conditionsFor; }
    static fromConfig() { return new OrdersDatabaseReader(); }
    actuallyDeadMethod() {}
}
export function localStatic() { return OrdersDatabaseReader.fromConfig(); }
export class LocalDerived extends OrdersDatabaseReader {
    localDerived() { return super.conditionsFor(); }
    static localStaticDerived() { return super.fromConfig(); }
}

";
    let service = r"
import { OrdersDatabaseReader as Reader } from './reader';
import * as readers from './reader';
export class OrdersService {
    private fallback!: Readonly<Reader> | undefined;
    constructor(private readonly reader: Reader) {}
    load() { this.reader.getOrder(); }
    loadFallback() { this.fallback?.getOrders(); }
    fromConfig() { readers.OrdersDatabaseReader.fromConfig(); }
}
export class DerivedReader extends Reader {
    derived() { super.conditionsFor(); return super.conditionsFor; }
}
export function typed(repo: Reader | null) { repo?.getOrder(); }
export function annotated() { const r: Reader = new Reader(); r.getOrder(); }
export function constructed() { const r = new Reader(); r.getOrder(); }
export function unknown() {
    const r = { actuallyDeadMethod() {} };
    r.actuallyDeadMethod();
    const fake: any = r;
    fake.actuallyDeadMethod();
    let reassigned = new Reader();
    reassigned = fake;
    reassigned.actuallyDeadMethod();
    function shadows(r: any) { r.actuallyDeadMethod(); }
    shadows(r);
}
";
    let mut snapshot = Snapshot::default();
    for (path, source) in [("reader.ts", reader), ("service.ts", service)] {
        let source_type = oxc_span::SourceType::ts();
        let (container, symbols) = crate::project::build_file(path, source, source_type);
        snapshot
            .containers
            .insert(container.container_id.clone(), container);
        snapshot
            .symbols
            .extend(symbols.into_iter().map(|s| (s.symbol_id.clone(), s)));
    }
    link_snapshot(&mut snapshot, None, None, &crate::project::project)?;

    let incoming = |name: &str, kind: Option<EdgeKind>| -> Result<Vec<&str>, String> {
        let target = snapshot
            .live_symbols()
            .find(|(_, s)| s.display_name == name)
            .ok_or_else(|| format!("Missing symbol {name}"))?
            .0;
        let mut callers: Vec<_> = snapshot
            .live_symbols()
            .filter(|(_, s)| {
                s.refs.iter().any(|edge| {
                    &edge.to == target && kind.as_ref().is_none_or(|kind| &edge.kind == kind)
                })
            })
            .map(|(_, s)| s.display_name.as_str())
            .collect();
        callers.sort_unstable();
        Ok(callers)
    };
    for (name, callers) in [
        (
            "conditionsFor",
            vec![
                "DerivedReader.derived",
                "LocalDerived.localDerived",
                "OrdersDatabaseReader.getOrder",
                "OrdersDatabaseReader.getOrders",
            ],
        ),
        ("#normalize", vec!["OrdersDatabaseReader.conditionsFor"]),
        (
            "getOrder",
            vec!["OrdersService.load", "annotated", "constructed", "typed"],
        ),
        ("getOrders", vec!["OrdersService.loadFallback"]),
        (
            "fromConfig",
            vec![
                "LocalDerived.localStaticDerived",
                "OrdersService.fromConfig",
                "localStatic",
            ],
        ),
    ] {
        assert_eq!(
            incoming(
                &format!("OrdersDatabaseReader.{name}"),
                Some(EdgeKind::Calls)
            )?,
            callers,
            "{name}"
        );
    }
    assert_eq!(
        incoming(
            "OrdersDatabaseReader.conditionsFor",
            Some(EdgeKind::References)
        )?,
        ["DerivedReader.derived", "OrdersDatabaseReader.callback"]
    );
    assert!(incoming("OrdersDatabaseReader.actuallyDeadMethod", None)?.is_empty());
    assert!(incoming("OrdersDatabaseReader", Some(EdgeKind::References))?.contains(&"localStatic"));
    Ok(())
}

#[test]
fn links_members_of_lexically_known_iterable_elements() -> Result<(), String> {
    let mesh = "export class MeshSession {\n    isOpen(): boolean { return true; }\n}\n";
    let hub = r"
import { MeshSession } from './mesh';

class Other extends MeshSession {
    override isOpen() { return false; }
}
function areOthers(sessions: ReadonlySet<MeshSession>): sessions is ReadonlySet<Other> {
    return [...sessions].every(session => session instanceof Other);
}

export class Hub {
    private readonly sessions = new Set<MeshSession>();
    fromField() {
        for (const session of this.sessions) session.isOpen();
    }
    fromParameter(sessions: ReadonlySet<MeshSession>) {
        for (const session of sessions) session.isOpen();
    }
    fromArray(sessions: readonly MeshSession[]) {
        for (const session of sessions) session.isOpen();
    }
    fromLocal() {
        const sessions = new Set<MeshSession>();
        for (const session of sessions) session.isOpen();
    }
    fromShadowed<Set>(sessions: Set) {
        for (const session of sessions) session.isOpen();
    }
    mutated(sessions: Set<MeshSession>, other: unknown) {
        for (let session of sessions) {
            session = other;
            session.isOpen();
        }
    }
    narrowedElement(sessions: ReadonlySet<MeshSession>) {
        for (const session of sessions) {
            if (session instanceof Other) session.isOpen();
        }
    }
    narrowedParameter(sessions: ReadonlySet<MeshSession>) {
        if (!areOthers(sessions)) return;
        for (const session of sessions) session.isOpen();
    }
    narrowedField() {
        if (!areOthers(this.sessions)) return;
        for (const session of this.sessions) session.isOpen();
    }
}
export class PublicHub {
    readonly sessions = new Set<MeshSession>();
    explicitThis(this: OtherHub) {
        for (const session of this.sessions) session.isOpen();
    }
}
class OtherHub extends PublicHub {
    override readonly sessions = new Set<Other>();
}
";
    let mut snapshot = Snapshot::default();
    for (path, source) in [("mesh.ts", mesh), ("hub.ts", hub)] {
        let (container, symbols) =
            crate::project::build_file(path, source, oxc_span::SourceType::ts());
        snapshot
            .containers
            .insert(container.container_id.clone(), container);
        snapshot
            .symbols
            .extend(symbols.into_iter().map(|s| (s.symbol_id.clone(), s)));
    }
    link_snapshot(&mut snapshot, None, None, &crate::project::project)?;

    let target = snapshot
        .live_symbols()
        .find(|(_, s)| s.display_name == "MeshSession.isOpen")
        .unwrap()
        .0;
    for (name, expected) in [
        ("Hub.fromField", true),
        ("Hub.fromParameter", true),
        ("Hub.fromArray", true),
        ("Hub.fromLocal", true),
        ("Hub.fromShadowed", false),
        ("Hub.mutated", false),
        ("Hub.narrowedElement", false),
        ("Hub.narrowedParameter", false),
        ("Hub.narrowedField", false),
        ("PublicHub.explicitThis", false),
    ] {
        let (_, symbol) = snapshot
            .live_symbols()
            .find(|(_, s)| s.display_name == name)
            .unwrap();
        assert_eq!(
            symbol
                .refs
                .iter()
                .any(|edge| edge.kind == EdgeKind::Calls && edge.to == *target),
            expected,
            "{name}: {:?}",
            symbol.refs
        );
        assert_eq!(
            symbol
                .refs
                .iter()
                .any(|edge| edge.kind == EdgeKind::UnresolvedMemberCall && edge.to == "isOpen/0"),
            !expected,
            "{name}: {:?}",
            symbol.refs
        );
    }
    Ok(())
}

#[test]
fn emits_unresolved_member_calls_for_unknown_receivers_and_skips_noise() -> Result<(), String> {
    let mesh = r"
export class MeshSession {
    isOpen(): boolean { return true; }
    speaks(lang: string): boolean { return lang.length > 0; }
}
";
    let deps_src = r"
export interface OrdersRepo {
    editNotes(id: string, note: string): void;
}
export interface AppDeps {
    orders: OrdersRepo;
}
export const sharedDeps = { orders: { editNotes(_id: string, _note: string) {} } };
";
    let hub = r"
import { MeshSession } from './mesh';
import { AppDeps, sharedDeps } from './deps';

function withSession(cb: (s: unknown) => void) { cb(null); }

export class Hub {
    private dialerFor(_peer: string): unknown { return {}; }
    probeSet(sessions: Iterable<unknown>, peer: string) {
        for (const session of sessions) {
            if (session?.isOpen()) {
                session.speaks('en');
            }
        }
        this.dialerFor(peer).update(1, 2);
    }
    probeCallbacks() {
        withSession((cb) => cb.speaks('fr'));
    }
    probePick(picked: Pick<MeshSession, 'isOpen'>) {
        return picked.isOpen();
    }
    probeNested(deps: AppDeps, untypedDeps: any) {
        deps.orders.editNotes('1', 'a');
        untypedDeps.orders.editNotes('2', 'b');
        sharedDeps.orders.editNotes('3', 'c');
    }
    probeResolved(known: MeshSession) {
        return known.isOpen();
    }
    probeNoise() {
        'x'.trim();
        [1, 2].map((x) => x);
        Math.max(1, 2);
        JSON.stringify({});
        console.log('ok');
        Promise.all([]);
    }
}
";
    let mut snapshot = Snapshot::default();
    for (path, source) in [("mesh.ts", mesh), ("deps.ts", deps_src), ("hub.ts", hub)] {
        let (container, symbols) =
            crate::project::build_file(path, source, oxc_span::SourceType::ts());
        snapshot
            .containers
            .insert(container.container_id.clone(), container);
        snapshot
            .symbols
            .extend(symbols.into_iter().map(|s| (s.symbol_id.clone(), s)));
    }
    link_snapshot(&mut snapshot, None, None, &crate::project::project)?;

    let refs_of = |name: &str| -> Vec<(String, EdgeKind)> {
        let sv = snapshot
            .live_symbols()
            .find(|(_, s)| s.display_name == name)
            .expect(name)
            .1;
        sv.refs
            .iter()
            .map(|e| (e.to.clone(), e.kind.clone()))
            .collect()
    };

    let probe_set = refs_of("Hub.probeSet");
    assert!(
        probe_set.contains(&("isOpen/0".into(), EdgeKind::UnresolvedMemberCall)),
        "{probe_set:?}"
    );
    assert!(
        probe_set.contains(&("speaks/1".into(), EdgeKind::UnresolvedMemberCall)),
        "{probe_set:?}"
    );
    assert!(
        probe_set.contains(&("update/2".into(), EdgeKind::UnresolvedMemberCall)),
        "{probe_set:?}"
    );

    let probe_cb = refs_of("Hub.probeCallbacks");
    assert!(
        probe_cb.contains(&("speaks/1".into(), EdgeKind::UnresolvedMemberCall)),
        "{probe_cb:?}"
    );

    let probe_pick = refs_of("Hub.probePick");
    assert!(
        probe_pick.contains(&("isOpen/0".into(), EdgeKind::UnresolvedMemberCall)),
        "{probe_pick:?}"
    );

    let probe_nested = refs_of("Hub.probeNested");
    assert!(
        probe_nested.contains(&("editNotes/2".into(), EdgeKind::UnresolvedMemberCall)),
        "{probe_nested:?}"
    );

    let probe_resolved = refs_of("Hub.probeResolved");
    assert!(
        !probe_resolved
            .iter()
            .any(|(_, k)| k.is_unresolved_member_call()),
        "resolved call must not emit UnresolvedMemberCall: {probe_resolved:?}"
    );

    let probe_noise = refs_of("Hub.probeNoise");
    assert!(
        !probe_noise
            .iter()
            .any(|(_, k)| k.is_unresolved_member_call()),
        "literal/global noise must not emit UnresolvedMemberCall: {probe_noise:?}"
    );
    Ok(())
}

#[test]
fn react_lazy_dynamic_imports_and_wrappers_link_through_jsx() -> Result<(), String> {
    let mut fixture = Fixture::default();
    fixture.add(
        "src/Page.tsx",
        "",
        &[
            ("Page", "export default function Page() { return <div />; }"),
            ("Hidden", "export function Hidden() { return null; }"),
        ],
    );
    fixture.add(
        "src/Modal.jsx",
        "",
        &[("Modal", "export function Modal() { return <dialog />; }")],
    );
    fixture.add(
        "src/ui.tsx",
        "import React, { lazy, memo, forwardRef } from 'react';",
        &[
            ("loadModule", "export const loadModule = () => import('./Modal');"),
            ("Inner", "function Inner() { return <div />; }"),
            ("Wrapped", "export const Wrapped = memo(Inner);"),
            (
                "Forwarded",
                "export const Forwarded = React.forwardRef(Inner);",
            ),
            (
                "OtherForward",
                "export const OtherForward = forwardRef(Inner);",
            ),
            ("OtherMemo", "export const OtherMemo = React.memo(Inner);"),
            (
                "LazyPage",
                "export const LazyPage = React.lazy(() => import('./Page'));",
            ),
            (
                "BareLazy",
                "export const BareLazy = lazy(() => import('./Page'));",
            ),
            ("NamedLazy", "export const NamedLazy = lazy(() => import('./Modal').then(m => ({default: m.Modal})));"),
            (
                "loadModal",
                "export async function loadModal() { return (await import('./Modal')).Modal; }",
            ),
        ],
    );
    fixture.add(
        "src/use.jsx",
        "import { Wrapped, Forwarded } from './ui';",
        &[
            (
                "view",
                "export function view() { return <><Wrapped /><Forwarded /></>; }",
            ),
            (
                "callWrapper",
                "export function callWrapper() { return Wrapped(); }",
            ),
        ],
    );
    fixture.link()?;
    for wrapper in ["Wrapped", "Forwarded", "OtherForward", "OtherMemo"] {
        fixture.assert_edges(wrapper, &[("Inner", EdgeKind::References)]);
    }
    for lazy in ["LazyPage", "BareLazy"] {
        fixture.assert_edges(lazy, &[("Page", EdgeKind::References)]);
    }
    fixture.assert_edges("loadModal", &[("Modal", EdgeKind::References)]);
    fixture.assert_edges("loadModule", &[("Modal", EdgeKind::References)]);
    fixture.assert_edges("NamedLazy", &[("Modal", EdgeKind::References)]);
    fixture.assert_edges(
        "view",
        &[
            ("Wrapped", EdgeKind::References),
            ("Forwarded", EdgeKind::References),
        ],
    );
    fixture.assert_edges("callWrapper", &[("Wrapped", EdgeKind::Calls)]);
    Ok(())
}
