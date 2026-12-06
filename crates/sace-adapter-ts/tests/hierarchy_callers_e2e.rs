//! End-to-end tests for TypeScript class inheritance call-graph resolution
//! (`extends`, `this.method()`, `super.method()`, subclass receivers, static inheritance,
//! cross-file barrels, and cyclic `extends` termination).

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use sace_adapter_ts::TsAdapter;
use sace_engine::{
    LanguageAdapter,
    bloat_guard::{BloatPolicyOptions, BloatSignalKind, analyze_snapshots},
};
use sace_model::{EdgeKind, RepoPolicy, Snapshot};

static NEXT_SCRATCH: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn import_workspace(name: &str, files: &[(&str, &str)]) -> (Scratch, Snapshot) {
    let dir = Scratch(std::env::temp_dir().join(format!(
        "sace-ts-hierarchy-{}-{}-{name}",
        std::process::id(),
        NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed)
    )));
    let _ = std::fs::remove_dir_all(&dir.0);
    let mut paths = Vec::with_capacity(files.len());
    for (rel, content) in files {
        let full = dir.0.join(rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, content).unwrap();
        paths.push((*rel).to_owned());
    }
    let adapter = TsAdapter::default();
    let snapshot = adapter
        .import_files(&dir.0.to_string_lossy(), &paths)
        .unwrap();
    (dir, snapshot)
}

fn symbol_id_by_name<'a>(snapshot: &'a Snapshot, display_name: &str) -> &'a str {
    snapshot
        .live_symbols()
        .find(|(_, sym)| sym.display_name == display_name)
        .map_or_else(
            || panic!("missing symbol `{display_name}`"),
            |(id, _)| id.as_str(),
        )
}

fn incoming_callers<'a>(
    snapshot: &'a Snapshot,
    display_name: &str,
    kind: Option<&EdgeKind>,
) -> Vec<&'a str> {
    let target = symbol_id_by_name(snapshot, display_name);
    let mut callers: Vec<&str> = snapshot
        .live_symbols()
        .filter(|(_, sym)| {
            sym.refs
                .iter()
                .any(|edge| edge.to == target && kind.is_none_or(|wanted| &edge.kind == wanted))
        })
        .map(|(_, sym)| sym.display_name.as_str())
        .collect();
    callers.sort_unstable();
    callers
}

#[test]
fn mesh_session_sign_called_by_two_cross_file_subclasses_is_not_orphaned() {
    let (_dir, snapshot) = import_workspace(
        "mesh-session",
        &[
            (
                "src/mesh-session.ts",
                r"
export abstract class MeshSession {
    protected sign(payload: string): string {
        return `sig:${payload}`;
    }

    public verify(token: string): boolean {
        return token.startsWith('sig:');
    }

    protected trulyUnused(): void {}
}
",
            ),
            (
                "src/kiosk-session.ts",
                r"
import { MeshSession } from './mesh-session';

export class KioskSession extends MeshSession {
    sendFrame(payload: string): string {
        const build = () => this.sign(payload);
        return build();
    }

    checkFrame(token: string): boolean {
        return this.verify(token);
    }
}
",
            ),
            (
                "src/relay-session.ts",
                r"
import { MeshSession } from './mesh-session';

export class RelaySession extends MeshSession {
    protected override sign(payload: string): string {
        return `relay:${super.sign(payload)}`;
    }

    checkRelay(token: string): boolean {
        return this.verify(token);
    }
}
",
            ),
        ],
    );

    assert_eq!(
        incoming_callers(&snapshot, "MeshSession.sign", Some(&EdgeKind::Calls)),
        vec!["KioskSession.sendFrame", "RelaySession.sign"]
    );
    assert_eq!(
        incoming_callers(&snapshot, "MeshSession.verify", Some(&EdgeKind::Calls)),
        vec!["KioskSession.checkFrame", "RelaySession.checkRelay"]
    );
    assert_eq!(
        incoming_callers(&snapshot, "MeshSession", Some(&EdgeKind::Extends)),
        vec!["KioskSession", "RelaySession"]
    );
    assert!(
        incoming_callers(&snapshot, "MeshSession.trulyUnused", None).is_empty(),
        "unreferenced base method must still have zero callers"
    );

    // Verify lazy single-symbol analysis (`analyze_symbol`) produces identical edges.
    let adapter = TsAdapter::default();
    for caller_name in ["KioskSession.sendFrame", "RelaySession.sign"] {
        let id = symbol_id_by_name(&snapshot, caller_name);
        let (refs, _) = adapter
            .analyze_symbol(&snapshot, &snapshot.symbols[id])
            .unwrap();
        assert_eq!(refs, snapshot.symbols[id].refs, "{caller_name}");
    }

    // Verify `audit_bloat` dead-code detection does NOT flag `MeshSession.sign` or
    // `MeshSession.verify`, while still flagging `MeshSession.trulyUnused`.
    let report = analyze_snapshots(
        &Snapshot::default(),
        &snapshot,
        Some(&adapter),
        &BloatPolicyOptions::audit_default(&RepoPolicy::default()),
    );
    let orphan_ids: Vec<&str> = report
        .signals
        .iter()
        .filter(|signal| signal.kind == BloatSignalKind::OrphanSymbol)
        .flat_map(|signal| signal.symbol_ids.iter().map(String::as_str))
        .collect();
    let sign_id = symbol_id_by_name(&snapshot, "MeshSession.sign");
    let verify_id = symbol_id_by_name(&snapshot, "MeshSession.verify");
    let unused_id = symbol_id_by_name(&snapshot, "MeshSession.trulyUnused");
    assert!(
        !orphan_ids.contains(&sign_id),
        "MeshSession.sign must not be flagged as unreferenced: {orphan_ids:?}"
    );
    assert!(
        !orphan_ids.contains(&verify_id),
        "MeshSession.verify must not be flagged as unreferenced: {orphan_ids:?}"
    );
    assert!(
        orphan_ids.contains(&unused_id),
        "MeshSession.trulyUnused should still be flagged as unreferenced: {orphan_ids:?}"
    );
}

#[test]
fn three_level_cross_file_hierarchy_and_barrel_reexports() {
    let (_dir, snapshot) = import_workspace(
        "three-level",
        &[
            (
                "src/grand-parent.ts",
                r"
export class GrandParent {
    protected sign(data: string): string {
        return data;
    }

    protected baseOnly(): number {
        return 1;
    }

    static createDefault(): string {
        return 'default';
    }

    #secret(): string {
        return 'grand-secret';
    }

    readGrandSecret(): string {
        return this.#secret();
    }
}
",
            ),
            ("src/barrel.ts", "export * from './grand-parent';\n"),
            (
                "src/parent.ts",
                r"
import { GrandParent } from './barrel';

export class Parent extends GrandParent {
    protected midHelper(): number {
        return 2;
    }
}
",
            ),
            (
                "src/child.ts",
                r"
import { Parent } from './parent';

export class Child extends Parent {
    #secret(): string {
        return 'child-secret';
    }

    run(): string {
        this.midHelper();
        super.baseOnly();
        this.#secret();
        return this.sign('payload');
    }

    static boot(): string {
        return this.createDefault();
    }

    static bootSuper(): string {
        return super.createDefault();
    }
}
",
            ),
        ],
    );

    assert_eq!(
        incoming_callers(&snapshot, "GrandParent.sign", Some(&EdgeKind::Calls)),
        vec!["Child.run"]
    );
    assert_eq!(
        incoming_callers(&snapshot, "GrandParent.baseOnly", Some(&EdgeKind::Calls)),
        vec!["Child.run"]
    );
    assert_eq!(
        incoming_callers(&snapshot, "Parent.midHelper", Some(&EdgeKind::Calls)),
        vec!["Child.run"]
    );
    assert_eq!(
        incoming_callers(
            &snapshot,
            "GrandParent.createDefault",
            Some(&EdgeKind::Calls)
        ),
        vec!["Child.boot", "Child.bootSuper"]
    );
    // Private `#secret` must remain scoped to its declaring class and never cross inheritance.
    assert_eq!(
        incoming_callers(&snapshot, "GrandParent.#secret", Some(&EdgeKind::Calls)),
        vec!["GrandParent.readGrandSecret"]
    );
    assert_eq!(
        incoming_callers(&snapshot, "Child.#secret", Some(&EdgeKind::Calls)),
        vec!["Child.run"]
    );
}

#[test]
fn external_subclass_receivers_new_expression_and_static_inheritance() {
    let (_dir, snapshot) = import_workspace(
        "external-receivers",
        &[
            (
                "src/base.ts",
                r"
export class Base {
    sign(msg: string): string {
        return msg;
    }

    overrideMe(): string {
        return 'base';
    }

    static fromEnv(): Base {
        return new Base();
    }
}
",
            ),
            (
                "src/sub.ts",
                r"
import { Base } from './base';

export class Sub extends Base {
    override overrideMe(): string {
        return 'sub';
    }
}
",
            ),
            (
                "src/ns-sub.ts",
                r"
import * as baseNs from './base';

export class NsSub extends baseNs.Base {
    run(): string {
        return this.sign('ns');
    }
}
",
            ),
            (
                "src/caller.ts",
                r"
import { Sub } from './sub';
import * as subMod from './sub';

export function byParam(s: Sub): string {
    return s.sign('param');
}

export function byAnnotation(raw: unknown): string {
    const s: Sub = raw as Sub;
    return s.sign('annotated');
}

export function byConstNew(): string {
    const s = new Sub();
    return s.sign('const-new');
}

export function byDirectNew(): string {
    return new Sub().sign('direct-new');
}

export function byNamespaceNew(): string {
    return new subMod.Sub().sign('ns-new');
}

export function byDirectNewOverride(): string {
    return new Sub().overrideMe();
}

export function byStaticSub() {
    return Sub.fromEnv();
}

export class Holder {
    constructor(private readonly sub: Sub) {}

    go(): string {
        return this.sub.sign('field');
    }
}
",
            ),
        ],
    );

    assert_eq!(
        incoming_callers(&snapshot, "Base.sign", Some(&EdgeKind::Calls)),
        vec![
            "Holder.go",
            "NsSub.run",
            "byAnnotation",
            "byConstNew",
            "byDirectNew",
            "byNamespaceNew",
            "byParam",
        ]
    );
    assert_eq!(
        incoming_callers(&snapshot, "Sub.overrideMe", Some(&EdgeKind::Calls)),
        vec!["byDirectNewOverride"]
    );
    assert!(
        incoming_callers(&snapshot, "Base.overrideMe", Some(&EdgeKind::Calls)).is_empty(),
        "overridden method on Sub must dispatch to Sub.overrideMe, not Base.overrideMe"
    );
    assert_eq!(
        incoming_callers(&snapshot, "Base.fromEnv", Some(&EdgeKind::Calls)),
        vec!["byStaticSub"]
    );
}

#[test]
fn same_file_inherited_field_and_override_dispatch() {
    let (_dir, snapshot) = import_workspace(
        "same-file-fields",
        &[(
            "src/local.ts",
            r"
class Signer {
    sign(): string {
        return 'ok';
    }
}

class Base {
    protected readonly signer = new Signer();

    ping(): string {
        return 'base-ping';
    }
}

class Sub extends Base {
    override ping(): string {
        return `sub:${super.ping()}`;
    }

    run(): string {
        this.signer.sign();
        return this.ping();
    }
}
",
        )],
    );

    assert_eq!(
        incoming_callers(&snapshot, "Signer.sign", Some(&EdgeKind::Calls)),
        vec!["Sub.run"]
    );
    assert_eq!(
        incoming_callers(&snapshot, "Sub.ping", Some(&EdgeKind::Calls)),
        vec!["Sub.run"]
    );
    assert_eq!(
        incoming_callers(&snapshot, "Base.ping", Some(&EdgeKind::Calls)),
        vec!["Sub.ping"]
    );
}

#[test]
fn cyclic_extends_terminates_safely_without_hanging() {
    let (_dir, snapshot) = import_workspace(
        "cyclic-extends",
        &[
            (
                "src/local-cycles.ts",
                r"
class SelfLoop extends SelfLoop {
    run(): void {
        this.missing();
        super.missing();
    }
}

class Alpha extends Beta {
    a(): void {
        this.missing();
        super.a();
    }
}

class Beta extends Alpha {
    b(): void {
        this.missing();
    }
}
",
            ),
            (
                "src/cycle-a.ts",
                r"
import { CycleB } from './cycle-b';

export class CycleA extends CycleB {
    callMissing(): void {
        this.nonExistent();
        super.nonExistent();
    }
}
",
            ),
            (
                "src/cycle-b.ts",
                r"
import { CycleA } from './cycle-a';

export class CycleB extends CycleA {
    fromB(): void {
        this.nonExistent();
    }
}
",
            ),
            (
                "src/entry.ts",
                r"
import { CycleA } from './cycle-a';

export function invokeCycle(): void {
    new CycleA().nonExistent();
    CycleA.missingStatic();
}
",
            ),
        ],
    );

    // Must terminate cleanly and never emit a self-edge on `Alpha.a` from `super.a()`.
    let alpha_a = symbol_id_by_name(&snapshot, "Alpha.a");
    assert!(
        !snapshot.symbols[alpha_a]
            .refs
            .iter()
            .any(|edge| edge.to == alpha_a),
        "super.a() on cyclic extends must never produce a self-edge"
    );

    // Lazy `analyze_symbol` on a cyclic class method must also terminate cleanly.
    let adapter = TsAdapter::default();
    let cycle_a_call = symbol_id_by_name(&snapshot, "CycleA.callMissing");
    let (refs, _) = adapter
        .analyze_symbol(&snapshot, &snapshot.symbols[cycle_a_call])
        .unwrap();
    assert_eq!(refs, snapshot.symbols[cycle_a_call].refs);
}
