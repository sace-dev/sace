//! End-to-end tests for TypeScript interface, `implements`, `extends`, and abstract-class
//! method dispatch resolution.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use sace_adapter_ts::TsAdapter;
use sace_engine::LanguageAdapter;
use sace_engine::bloat_guard::{BloatPolicyOptions, BloatSignalKind, analyze_snapshots};
use sace_model::{EdgeKind, Snapshot, SymbolId};

static NEXT_SCRATCH: AtomicUsize = AtomicUsize::new(0);

struct ScratchProject(PathBuf);

impl Drop for ScratchProject {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn import_project(files: &[(&str, &str)]) -> Result<Snapshot, String> {
    let dir = ScratchProject(std::env::temp_dir().join(format!(
        "sace-ts-iface-e2e-{}-{}",
        std::process::id(),
        NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed)
    )));
    let _ = std::fs::remove_dir_all(&dir.0);
    for (rel, content) in files {
        let full = dir.0.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&full, content).map_err(|e| e.to_string())?;
    }
    let adapter = TsAdapter::default();
    let root = dir.0.to_string_lossy().into_owned();
    let paths: Vec<String> = files.iter().map(|(rel, _)| (*rel).to_owned()).collect();
    adapter.import_files(&root, &paths)
}

fn symbol_id(snapshot: &Snapshot, display_name: &str) -> Result<SymbolId, String> {
    snapshot
        .live_symbols()
        .find(|(_, sym)| sym.display_name == display_name)
        .map(|(id, _)| id.clone())
        .ok_or_else(|| format!("missing symbol `{display_name}`"))
}

fn callers_by_kind(
    snapshot: &Snapshot,
    callee_name: &str,
    kind: &EdgeKind,
) -> Result<BTreeSet<String>, String> {
    let callee = symbol_id(snapshot, callee_name)?;
    Ok(snapshot
        .live_symbols()
        .filter(|(_, sym)| {
            sym.refs
                .iter()
                .any(|edge| edge.to == callee && &edge.kind == kind)
        })
        .map(|(_, sym)| sym.display_name.clone())
        .collect())
}

#[test]
fn same_file_interface_dispatch_and_implements_edges() -> Result<(), String> {
    let snapshot = import_project(&[(
        "src/orders.ts",
        r#"
export interface OrderStore {
    save(order: string): void;
}

export class SqlOrderStore implements OrderStore {
    save(order: string): void {}
    unusedHelper(): void {}
}

export function run(store: OrderStore): void {
    store.save("ord-1");
}
"#,
    )])?;

    let save_callers = callers_by_kind(&snapshot, "SqlOrderStore.save", &EdgeKind::Calls)?;
    assert_eq!(save_callers, BTreeSet::from(["run".to_owned()]));

    let iface_callers = callers_by_kind(&snapshot, "OrderStore", &EdgeKind::Calls)?;
    assert_eq!(iface_callers, BTreeSet::from(["run".to_owned()]));

    let iface_impls = callers_by_kind(&snapshot, "OrderStore", &EdgeKind::Implements)?;
    assert!(iface_impls.contains("SqlOrderStore"));
    assert!(iface_impls.contains("SqlOrderStore.save"));
    assert!(!iface_impls.contains("SqlOrderStore.unusedHelper"));

    let helper_callers =
        callers_by_kind(&snapshot, "SqlOrderStore.unusedHelper", &EdgeKind::Calls)?;
    assert!(helper_callers.is_empty());

    let adapter = TsAdapter::default();
    let save_id = symbol_id(&snapshot, "SqlOrderStore.save")?;
    let run_id = symbol_id(&snapshot, "run")?;
    assert!(adapter.impacted(&snapshot, &save_id).contains(&run_id));
    Ok(())
}

#[test]
fn cross_file_multiple_implementors_and_bloat_audit_no_false_orphans() -> Result<(), String> {
    let files = [
        (
            "src/store.ts",
            "export interface OrderStore {\n    save(order: string): void;\n}\n",
        ),
        (
            "src/sql.ts",
            "import type { OrderStore } from \"./store\";\nexport class SqlOrderStore implements OrderStore {\n    save(order: string): void {}\n}\n",
        ),
        (
            "src/memory.ts",
            "import { OrderStore } from \"./store\";\nexport class MemoryOrderStore implements OrderStore {\n    save(order: string): void {}\n}\n",
        ),
        (
            "src/runner.ts",
            r#"import { OrderStore } from "./store";
export function run(store: OrderStore): void {
    store.save("ord-1");
}
export class OrderService {
    constructor(private readonly store: OrderStore) {}
    process(): void {
        this.store.save("ord-2");
    }
}
"#,
        ),
    ];
    let snapshot = import_project(&files)?;
    let expected_callers = BTreeSet::from(["run".to_owned(), "OrderService.process".to_owned()]);

    assert_eq!(
        callers_by_kind(&snapshot, "SqlOrderStore.save", &EdgeKind::Calls)?,
        expected_callers
    );
    assert_eq!(
        callers_by_kind(&snapshot, "MemoryOrderStore.save", &EdgeKind::Calls)?,
        expected_callers
    );
    assert_eq!(
        callers_by_kind(&snapshot, "OrderStore", &EdgeKind::Calls)?,
        expected_callers
    );

    let iface_impls = callers_by_kind(&snapshot, "OrderStore", &EdgeKind::Implements)?;
    assert_eq!(
        iface_impls,
        BTreeSet::from([
            "SqlOrderStore".to_owned(),
            "SqlOrderStore.save".to_owned(),
            "MemoryOrderStore".to_owned(),
            "MemoryOrderStore.save".to_owned(),
        ])
    );

    let adapter = TsAdapter::default();
    let run_id = symbol_id(&snapshot, "run")?;
    let (reanalyzed_refs, _) = adapter.analyze_symbol(&snapshot, &snapshot.symbols[&run_id])?;
    assert_eq!(reanalyzed_refs, snapshot.symbols[&run_id].refs);

    let sql_save_id = symbol_id(&snapshot, "SqlOrderStore.save")?;
    let (sql_save_refs, _) = adapter.analyze_symbol(&snapshot, &snapshot.symbols[&sql_save_id])?;
    assert_eq!(sql_save_refs, snapshot.symbols[&sql_save_id].refs);

    let before = Snapshot::default();
    let report = analyze_snapshots(
        &before,
        &snapshot,
        Some(&adapter),
        &BloatPolicyOptions::default(),
    );
    let orphans: Vec<_> = report
        .signals
        .iter()
        .filter(|sig| sig.kind == BloatSignalKind::OrphanSymbol)
        .collect();
    assert!(
        orphans.is_empty(),
        "unexpected orphan signals for interface implementors: {orphans:#?}"
    );
    Ok(())
}

#[test]
fn extended_interface_transitive_dispatch_and_inherited_impl() -> Result<(), String> {
    let snapshot = import_project(&[
        (
            "src/store.ts",
            r"
export interface OrderStore {
    save(order: string): void;
}
export interface ExtendedStore extends OrderStore {
    find(id: string): string;
}
",
        ),
        (
            "src/impls.ts",
            r#"import { OrderStore, ExtendedStore } from "./store";
export class SqlOrderStore implements OrderStore {
    save(order: string): void {}
}
export class MemoryOrderStore implements ExtendedStore {
    save(order: string): void {}
    find(id: string): string { return id; }
}
export class BaseStore implements OrderStore {
    save(order: string): void {}
}
export class FullStore extends BaseStore implements ExtendedStore {
    find(id: string): string { return id; }
}
"#,
        ),
        (
            "src/runner.ts",
            r#"import { OrderStore, ExtendedStore } from "./store";
export function runBase(store: OrderStore): void {
    store.save("a");
}
export function runExtended(store: ExtendedStore): void {
    store.save("b");
    store.find("b");
}
"#,
        ),
    ])?;

    assert!(
        callers_by_kind(&snapshot, "OrderStore", &EdgeKind::Extends)?.contains("ExtendedStore")
    );
    assert_eq!(
        callers_by_kind(&snapshot, "SqlOrderStore.save", &EdgeKind::Calls)?,
        BTreeSet::from(["runBase".to_owned()])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "MemoryOrderStore.save", &EdgeKind::Calls)?,
        BTreeSet::from(["runBase".to_owned(), "runExtended".to_owned()])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "BaseStore.save", &EdgeKind::Calls)?,
        BTreeSet::from(["runBase".to_owned(), "runExtended".to_owned()])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "OrderStore", &EdgeKind::Calls)?,
        BTreeSet::from(["runBase".to_owned(), "runExtended".to_owned()])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "MemoryOrderStore.find", &EdgeKind::Calls)?,
        BTreeSet::from(["runExtended".to_owned()])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "FullStore.find", &EdgeKind::Calls)?,
        BTreeSet::from(["runExtended".to_owned()])
    );
    assert!(
        callers_by_kind(&snapshot, "OrderStore", &EdgeKind::Implements)?
            .contains("MemoryOrderStore.save")
    );
    assert!(
        callers_by_kind(&snapshot, "ExtendedStore", &EdgeKind::Implements)?
            .contains("MemoryOrderStore.find")
    );
    Ok(())
}

#[test]
fn abstract_class_extends_and_implements_dispatch() -> Result<(), String> {
    let snapshot = import_project(&[
        (
            "src/session.ts",
            r"
export abstract class Session {
    abstract sign(): string;
    verify(): boolean { return true; }
    token(): string { return this.sign(); }
}
",
        ),
        (
            "src/jwt.ts",
            r#"import { Session } from "./session";
export class JwtSession extends Session {
    sign(): string { return "jwt"; }
}
"#,
        ),
        (
            "src/mock.ts",
            r#"import { Session } from "./session";
export class MockSession implements Session {
    sign(): string { return "mock"; }
    verify(): boolean { return false; }
}
"#,
        ),
        (
            "src/auth.ts",
            r#"import { Session } from "./session";
import { JwtSession } from "./jwt";
export function authenticate(session: Session): void {
    session.sign();
    session.verify();
}
export function useJwt(jwt: JwtSession): void {
    jwt.sign();
    jwt.verify();
}
"#,
        ),
    ])?;

    assert_eq!(
        callers_by_kind(&snapshot, "Session.sign", &EdgeKind::Calls)?,
        BTreeSet::from(["Session.token".to_owned(), "authenticate".to_owned()])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "JwtSession.sign", &EdgeKind::Calls)?,
        BTreeSet::from([
            "Session.token".to_owned(),
            "authenticate".to_owned(),
            "useJwt".to_owned(),
        ])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "MockSession.sign", &EdgeKind::Calls)?,
        BTreeSet::from(["Session.token".to_owned(), "authenticate".to_owned()])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "Session.verify", &EdgeKind::Calls)?,
        BTreeSet::from(["authenticate".to_owned(), "useJwt".to_owned()])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "MockSession.verify", &EdgeKind::Calls)?,
        BTreeSet::from(["authenticate".to_owned()])
    );

    let sign_impls = callers_by_kind(&snapshot, "Session.sign", &EdgeKind::Implements)?;
    assert_eq!(
        sign_impls,
        BTreeSet::from(["JwtSession.sign".to_owned(), "MockSession.sign".to_owned()])
    );
    Ok(())
}

#[test]
fn generic_interface_barrel_alias_and_cyclic_interfaces_are_safe() -> Result<(), String> {
    let snapshot = import_project(&[
        (
            "src/repo.ts",
            "export interface Repository<T> {\n    save(item: T): void;\n}\n",
        ),
        (
            "src/barrel.ts",
            "export { Repository as OrderRepo } from \"./repo\";\n",
        ),
        (
            "src/alias.ts",
            "import type { OrderRepo } from \"./barrel\";\nexport type StoreAlias = OrderRepo<string>;\n",
        ),
        (
            "src/order_repo.ts",
            "import { OrderRepo } from \"./barrel\";\nexport class SqlOrderRepo implements OrderRepo<string> {\n    save(item: string): void {}\n}\n",
        ),
        (
            "src/cyclic.ts",
            r"
export interface CycleA extends CycleB {
    ping(): void;
}
export interface CycleB extends CycleA {
    pong(): void;
}
export class CycleImpl implements CycleA {
    ping(): void {}
    pong(): void {}
}
",
        ),
        (
            "src/caller.ts",
            r#"import type { StoreAlias } from "./alias";
import { CycleA } from "./cyclic";
export function persist(repo: StoreAlias): void {
    repo.save("order-1");
}
export function touchCycle(cycle: CycleA): void {
    cycle.ping();
    cycle.pong();
}
"#,
        ),
    ])?;

    assert_eq!(
        callers_by_kind(&snapshot, "SqlOrderRepo.save", &EdgeKind::Calls)?,
        BTreeSet::from(["persist".to_owned()])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "Repository", &EdgeKind::Calls)?,
        BTreeSet::from(["persist".to_owned()])
    );
    assert!(
        callers_by_kind(&snapshot, "Repository", &EdgeKind::Implements)?.contains("SqlOrderRepo")
    );
    assert_eq!(
        callers_by_kind(&snapshot, "CycleImpl.ping", &EdgeKind::Calls)?,
        BTreeSet::from(["touchCycle".to_owned()])
    );
    assert_eq!(
        callers_by_kind(&snapshot, "CycleImpl.pong", &EdgeKind::Calls)?,
        BTreeSet::from(["touchCycle".to_owned()])
    );
    Ok(())
}

#[test]
fn commit_and_merge_allow_ts_unresolved_member_call_edges() -> Result<(), String> {
    mod in_process_ts {
        use super::TsAdapter;
        pub(super) struct InProcessTs(pub(super) TsAdapter);
        sace_engine::delegate_language_adapter! {
            impl LanguageAdapter for InProcessTs => |this| &this.0;
            fn validate_scoped(
                &self,
                _overlay_snapshot: &Snapshot,
                _to_check: &BTreeSet<SymbolId>,
            ) -> Result<(), Vec<Diagnostic>> {
                Ok(())
            }
            fn validate_scoped_with_hints(
                &self,
                _overlay_snapshot: &Snapshot,
                _to_check: &BTreeSet<SymbolId>,
                _hints: ValidationHints,
            ) -> Result<(), Vec<Diagnostic>> {
                Ok(())
            }
        }
    }
    use in_process_ts::InProcessTs;

    let base = import_project(&[
        (
            "src/session.ts",
            "export class MeshSession {\n  isOpen(): boolean {\n    return true;\n  }\n}\n",
        ),
        (
            "src/hub.ts",
            "export function checkHub(sessions: unknown[]): boolean {\n  for (const s of sessions as any[]) {\n    if (s?.isOpen()) return true;\n  }\n  return false;\n}\n",
        ),
    ])?;
    let hub_id = symbol_id(&base, "checkHub")?;
    let hub = base.symbols.get(&hub_id).ok_or("missing checkHub")?.clone();
    assert!(
        hub.refs
            .iter()
            .any(|e| e.kind == EdgeKind::UnresolvedMemberCall),
        "expected UnresolvedMemberCall edge on checkHub, got {:?}",
        hub.refs
    );

    let (mut store, root_commit) = sace_engine::MemoryStore::init_with_root(base, "main");
    sace_engine::ObjectStore::cas_ref(&mut store, "feature", None, root_commit)
        .map_err(|e| e.to_string())?;
    let adapter = InProcessTs(TsAdapter::default());
    let mut engine = sace_engine::CommitEngine::new(2);

    let tx_id = engine
        .begin_tx(&mut store, "agent-1", "feature")
        .map_err(|e| format!("{e:?}"))?;
    let mut updated = hub;
    updated.body = "export function checkHub(sessions: unknown[]): boolean {\n  // updated\n  for (const s of sessions as any[]) {\n    if (s?.isOpen()) return true;\n  }\n  return false;\n}".into();
    let diags = engine
        .stage_write(&store, &adapter, tx_id, updated, BTreeSet::new())
        .map_err(|e| format!("{e:?}"))?;
    assert!(diags.is_empty(), "stage diagnostics: {diags:?}");
    let commit = engine
        .commit(&mut store, &adapter, tx_id)
        .map_err(|e| format!("{e:?}"))?;

    let merged = sace_engine::MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        &[commit.commit_id],
        "main",
        "agent-1",
        &sace_engine::PolicyContext::TrustedImport,
    )
    .map_err(|e| e.to_string())?
    .map_err(|conflicts| format!("merge conflicts: {conflicts:?}"))?;
    assert!(!merged.commit_id.is_empty());
    Ok(())
}
