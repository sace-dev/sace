//! Issue #11 end to end: the Swift fixture package `adapters/swift/Tests/Fixtures/SamplePkg`
//! (multi-target `SwiftPM`: `Core` library, `App` executable, `CoreTests` mixing `XCTestCase`
//! and Swift Testing `@Test`, `@Sendable` closures, extensions, an actor) driven through the
//! UNCHANGED engine and in-process `sace-sgp` server.
//!
//! The graph is built by a stand-in Swift child adapter whose symbol bodies are sliced verbatim
//! out of the fixture files, so the suite needs no Swift toolchain. It pins:
//!
//! - the commit protocol for `language: "swift"` symbols (write, commit, concurrent write
//!   conflict, rebase);
//! - `find_impacted_tests` soundness for Swift seeds: an impacted Swift test is selected, or
//!   the plan falls back to the full suite (never a narrowed plan that drops it), and touching
//!   `Package.swift` always forces a full run; in a mixed Rust + Swift snapshot the Swift tests
//!   are still selected under the `swift` runner;
//! - `run_tests(impacted_only)` narrowing of `swift test` (`--filter`) and of `xcodebuild test`
//!   to `-only-testing:` ids derived from the fixture's `CoreTests` target.
//!
//! When a `swift` toolchain is on `PATH` (never assumed on Linux CI) the fixture is also built
//! and tested for real, and the real `sace-adapter-swift` sidecar (`SACE_SWIFT_ADAPTER`, else
//! `adapters/swift/.build/release/sace-adapter-swift`) imports it; without them those checks
//! print why they were skipped and pass.

use sace_adapter_stdio::StdioAdapter;
use sace_engine::{CompatClass, LanguageAdapter, SoundnessMode};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::runner_impact::is_fallback_path;
use sace_sgp::runner_impact::{ImpactTestPlan, ImpactedTest};
use sace_sgp::test_runner::{TestRunSpec, apply_impact_plan_in};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const FIXTURE_REL: &str = "adapters/swift/Tests/Fixtures/SamplePkg";
const MANIFEST: &str = "Package.swift";
const MODEL: &str = "Sources/Core/Model.swift";
const MAIN: &str = "Sources/App/Main.swift";
const TESTS: &str = "Tests/CoreTests/ModelTests.swift";

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn fixture_dir() -> PathBuf {
    workspace_root().join(FIXTURE_REL)
}

fn fixture(rel: &str) -> String {
    let path = fixture_dir().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The declaration of `src` starting at the unique line-start `header`, through its matching
/// closing brace (or the end of the line for a brace-less declaration). Doc comments and
/// attributes directly above stay with the declaration, as a Swift adapter attaches them.
fn decl<'a>(src: &'a str, header: &str) -> &'a str {
    let hits: Vec<usize> = src
        .match_indices(header)
        .map(|(at, _)| at)
        .filter(|at| *at == 0 || src.as_bytes()[at - 1] == b'\n')
        .collect();
    assert_eq!(
        hits.len(),
        1,
        "header `{header}` must start exactly one line"
    );
    let at = hits[0];
    let mut start = at;
    for line in src[..at].lines().rev() {
        let t = line.trim_start();
        if t.starts_with("///") || t.starts_with('@') {
            start -= line.len() + 1;
        } else {
            break;
        }
    }
    let body = &src[at..];
    let line_end = body.find('\n').unwrap_or(body.len());
    // A header ending in `(` (multi-line parameter list / call): skip to its matching `)`.
    let mut from = 0;
    if body[..line_end].trim_end().ends_with('(') {
        let close = matching(body, body[..line_end].rfind('(').unwrap(), '(', ')');
        let rest_end = body[close..].find('\n').map_or(body.len(), |n| close + n);
        if !body[close..rest_end].contains('{') {
            return &src[start..=at + close];
        }
        from = close;
    }
    let scope_end = body[from..].find('\n').map_or(body.len(), |n| from + n);
    match body[from..scope_end].find('{') {
        Some(open) => &src[start..=at + matching(body, from + open, '{', '}')],
        None => &src[start..at + line_end],
    }
}

/// Byte index in `text` of the `close` matching the `open` at byte `at`.
fn matching(text: &str, at: usize, open: char, close: char) -> usize {
    let mut depth = 0usize;
    for (i, c) in text[at..].char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return at + i;
            }
        }
    }
    panic!("unbalanced `{open}{close}` in fixture")
}

/// Stand-in Swift child: refs are kept from the staged version, the contract is the first
/// non-doc, non-attribute line (the declaration header).
#[derive(Debug)]
struct SwiftStandIn;

fn header_of(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|l| !l.starts_with("///") && !l.starts_with('@'))
        .unwrap_or_default()
        .to_string()
}

impl LanguageAdapter for SwiftStandIn {
    fn language(&self) -> &'static str {
        "swift"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.resolved_deps().contains(target))
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("not needed".into())
    }
    fn analyze_symbol(
        &self,
        _overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        Ok((
            symbol.refs.clone(),
            Contract::new("swift", header_of(&symbol.body)),
        ))
    }
}

/// One fixture symbol: id, fixture-relative file, kind, display name, declaration header,
/// structural parent, and `(target, edge kind)` refs.
struct Decl {
    id: &'static str,
    file: &'static str,
    kind: &'static str,
    name: &'static str,
    header: &'static str,
    parent: Option<&'static str>,
    refs: &'static [(&'static str, EdgeKind)],
}

#[expect(
    clippy::too_many_lines,
    reason = "one declarative table mirroring the fixture package"
)]
fn fixture_decls() -> Vec<Decl> {
    use EdgeKind::{Calls, Extends, Implements, Instantiates, TypeRef};
    vec![
        Decl {
            id: "swift_manifest",
            file: MANIFEST,
            kind: "variable",
            name: "package",
            header: "let package = Package(",
            parent: None,
            refs: &[],
        },
        Decl {
            id: "swift_currency",
            file: MODEL,
            kind: "enum",
            name: "Currency",
            header: "public enum Currency",
            parent: None,
            refs: &[],
        },
        Decl {
            id: "swift_money",
            file: MODEL,
            kind: "struct",
            name: "Money",
            header: "public struct Money",
            parent: None,
            refs: &[("swift_currency", TypeRef)],
        },
        Decl {
            id: "swift_money_description",
            file: MODEL,
            kind: "extension",
            name: "Money: CustomStringConvertible",
            header: "extension Money: CustomStringConvertible",
            parent: None,
            refs: &[("swift_money", Extends)],
        },
        Decl {
            id: "swift_price_rule",
            file: MODEL,
            kind: "protocol",
            name: "PriceRule",
            header: "public protocol PriceRule",
            parent: None,
            refs: &[("swift_money", TypeRef)],
        },
        Decl {
            id: "swift_percent_discount",
            file: MODEL,
            kind: "struct",
            name: "PercentDiscount",
            header: "public struct PercentDiscount",
            parent: None,
            refs: &[
                ("swift_price_rule", Implements),
                ("swift_money", Instantiates),
            ],
        },
        Decl {
            id: "swift_array_total",
            file: MODEL,
            kind: "extension",
            name: "Array where Element == Money",
            header: "extension Array where Element == Money",
            parent: None,
            refs: &[("swift_money", TypeRef)],
        },
        Decl {
            id: "swift_checkout_total",
            file: MODEL,
            kind: "function",
            name: "checkoutTotal",
            header: "public func checkoutTotal(",
            parent: None,
            refs: &[
                ("swift_money", Instantiates),
                ("swift_price_rule", TypeRef),
                ("swift_array_total", Calls),
            ],
        },
        Decl {
            id: "swift_ledger",
            file: MODEL,
            kind: "actor",
            name: "Ledger",
            header: "public actor Ledger",
            parent: None,
            refs: &[("swift_money", TypeRef), ("swift_array_total", Calls)],
        },
        Decl {
            id: "swift_sales_tax",
            file: MAIN,
            kind: "variable",
            name: "salesTax",
            header: "let salesTax",
            parent: None,
            refs: &[("swift_money", Instantiates)],
        },
        Decl {
            id: "swift_sample_app",
            file: MAIN,
            kind: "struct",
            name: "SampleApp",
            header: "struct SampleApp",
            parent: None,
            refs: &[
                ("swift_ledger", Instantiates),
                ("swift_money", Instantiates),
                ("swift_checkout_total", Calls),
                ("swift_percent_discount", Instantiates),
                ("swift_sales_tax", Calls),
            ],
        },
        Decl {
            id: "swift_model_tests",
            file: TESTS,
            kind: "class",
            name: "ModelTests",
            header: "final class ModelTests: XCTestCase",
            parent: None,
            refs: &[
                ("swift_money", Instantiates),
                ("swift_money_description", Calls),
                ("swift_ledger", Instantiates),
            ],
        },
        Decl {
            id: "swift_model_tests_ext",
            file: TESTS,
            kind: "extension",
            name: "ModelTests",
            header: "extension ModelTests",
            parent: Some("swift_model_tests"),
            refs: &[("swift_money", TypeRef), ("swift_array_total", Calls)],
        },
        Decl {
            id: "swift_checkout_tests",
            file: TESTS,
            kind: "struct",
            name: "CheckoutTests",
            header: "struct CheckoutTests",
            parent: None,
            refs: &[
                ("swift_checkout_total", Calls),
                ("swift_percent_discount", Instantiates),
                ("swift_ledger", Instantiates),
                ("swift_money", Instantiates),
            ],
        },
    ]
}

/// Repo-relative path of a fixture file (what the engine sees as `path_meta`).
fn repo_path(file: &str) -> String {
    format!("{FIXTURE_REL}/{file}")
}

fn ctr_id(file: &str) -> String {
    format!(
        "ctr_swift_{}",
        file.replace(['/', '.'], "_").to_ascii_lowercase()
    )
}

/// The fixture package as a committed-ready snapshot (bodies sliced from the real files).
fn fixture_snapshot() -> Snapshot {
    let sources: BTreeMap<&str, String> = [MANIFEST, MODEL, MAIN, TESTS]
        .into_iter()
        .map(|f| (f, fixture(f)))
        .collect();
    let mut symbols: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
    let mut containers: BTreeMap<ContainerId, Container> = BTreeMap::new();
    for (rank, d) in (1u64..).zip(fixture_decls()) {
        let cid = ctr_id(d.file);
        let c = containers.entry(cid.clone()).or_insert_with(|| {
            let mut c = Container::new(cid.as_str(), "swift", "module", repo_path(d.file), false);
            c.members.clear();
            c
        });
        c.members.push(d.id.to_string());
        let body = decl(&sources[d.file], d.header).to_string();
        let mut sv = SymbolVersion {
            symbol_id: d.id.into(),
            alive: true,
            language: "swift".into(),
            kind: d.kind.into(),
            display_name: d.name.into(),
            namespace: "value".into(),
            container_id: cid,
            parent_id: d.parent.map(Into::into),
            visibility: "public".into(),
            contract: Contract::new("swift", header_of(&body)),
            body,
            doc: String::new(),
            refs: d
                .refs
                .iter()
                .map(|(to, kind)| DependencyEdge {
                    to: (*to).to_string(),
                    kind: kind.clone(),
                })
                .collect(),
            order_rank: rank * 1024,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        symbols.insert(d.id.to_string(), sv);
    }
    for c in containers.values_mut() {
        c.rehash();
    }
    let mut snap = Snapshot::from_maps(symbols, containers);
    snap.compute_id();
    snap
}

struct Sgp<'a> {
    server: SgpServer,
    store: SqliteStore,
    adapter: &'a SwiftStandIn,
}

impl Sgp<'_> {
    fn new(adapter: &SwiftStandIn) -> Sgp<'_> {
        Sgp::with_snapshot(adapter, fixture_snapshot())
    }
    fn with_snapshot(adapter: &SwiftStandIn, snapshot: Snapshot) -> Sgp<'_> {
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        store.ensure_root(snapshot, "main").unwrap();
        Sgp {
            server: SgpServer::new(2, 10),
            store,
            adapter,
        }
    }
    fn tool(&mut self, agent: &str, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            self.adapter,
            &ToolRequest {
                session_id: agent.into(),
                tool: tool.into(),
                params,
            },
        );
        (resp.ok, resp.result)
    }
    fn ok(&mut self, agent: &str, tool: &str, params: Value) -> Value {
        let (ok, result) = self.tool(agent, tool, params);
        assert!(ok, "`{tool}` failed: {result}");
        result
    }
    fn begin(&mut self, agent: &str) -> u64 {
        self.ok(agent, "begin_tx", json!({}))["tx_id"]
            .as_u64()
            .unwrap()
    }
    fn write(&mut self, agent: &str, tx: u64, sid: &str, body: &str) {
        self.ok(
            agent,
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": sid, "body": body }),
        );
    }
    fn impacted(&mut self, agent: &str, params: Value) -> Value {
        self.ok(agent, "find_impacted_tests", params)
    }
}

/// Symbol ids of the plan's selected tests.
fn selected(plan: &Value) -> BTreeSet<String> {
    plan["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["symbol_id"].as_str().unwrap().to_string())
        .collect()
}

/// The soundness contract for a Swift seed: every test in `must_cover` is selected, or the
/// plan falls back to the full suite with a reason. A narrowed plan that drops one is unsound.
fn assert_sound(plan: &Value, must_cover: &[&str], what: &str) {
    if plan["fallback_to_full"].as_bool() == Some(true) {
        let reason = plan["fallback_reason"].as_str().unwrap_or_default();
        assert!(
            !reason.is_empty(),
            "{what}: fallback without a reason: {plan}"
        );
        return;
    }
    let got = selected(plan);
    for t in must_cover {
        assert!(
            got.contains(*t),
            "{what}: narrowed plan drops impacted Swift test `{t}`: {plan}"
        );
    }
}

/// The fixture's `Money` with an added `subtracting` method (a compatible public edit).
fn money_with_subtracting() -> String {
    decl(&fixture(MODEL), "public struct Money").replace(
        "    public func adding(",
        "    public func subtracting(_ other: Money) -> Money {\n        adding(Money(cents: -other.cents, currency: other.currency))\n    }\n\n    public func adding(",
    )
}

#[test]
fn swift_adapter_fixture_is_a_multi_target_swiftpm_package() {
    let manifest = fixture(MANIFEST);
    assert!(manifest.starts_with("// swift-tools-version:"));
    for target in [
        ".target(name: \"Core\")",
        ".executableTarget(name: \"App\", dependencies: [\"Core\"])",
        ".testTarget(name: \"CoreTests\", dependencies: [\"Core\"])",
    ] {
        assert!(manifest.contains(target), "Package.swift lacks {target}");
    }
    let model = fixture(MODEL);
    for needle in [
        "@Sendable (Money) -> Money",
        "extension Money: CustomStringConvertible",
        "extension Array where Element == Money",
        "public actor Ledger",
        "public protocol PriceRule: Sendable",
    ] {
        assert!(model.contains(needle), "Model.swift lacks `{needle}`");
    }
    let main = fixture(MAIN);
    assert!(main.contains("import Core") && main.contains("@main"));
    let tests = fixture(TESTS);
    for needle in [
        "import XCTest",
        "@testable import Core",
        "final class ModelTests: XCTestCase",
        "extension ModelTests",
        "@Suite(\"Checkout\")",
        "@Test(\"discount, then 8% tax\")",
        "@Test(arguments: [0, 10, 50, 100])",
        "group.addTask { @Sendable in",
    ] {
        assert!(tests.contains(needle), "ModelTests.swift lacks `{needle}`");
    }

    // Every fixture declaration slices out of its file, attributes and doc comments attached.
    let snap = fixture_snapshot();
    assert_eq!(snap.containers.len(), 4);
    assert_eq!(snap.live_symbols().count(), fixture_decls().len());
    let checkout = &snap.symbols["swift_checkout_tests"];
    assert!(
        checkout
            .body
            .starts_with("@Suite(\"Checkout\")\nstruct CheckoutTests {")
    );
    assert!(
        checkout
            .body
            .ends_with("#expect(balance == Money(cents: 55))\n    }\n}")
    );
    assert!(
        snap.symbols["swift_checkout_total"]
            .body
            .starts_with("/// Applies `rules` in order")
    );
    assert!(
        snap.symbols["swift_sales_tax"]
            .body
            .ends_with("currency: $0.currency) }")
    );
    assert!(
        snap.symbols["swift_sample_app"]
            .body
            .starts_with("@main\nstruct SampleApp {")
    );

    // SwiftPM / Xcode manifests are build inputs for every test.
    assert!(is_fallback_path(&repo_path(MANIFEST)));
    assert!(!is_fallback_path(&repo_path(MODEL)));
    assert!(!is_fallback_path(&repo_path(TESTS)));
}

#[test]
fn swift_adapter_commit_protocol_conflicts_and_rebase_on_sqlite() {
    let adapter = SwiftStandIn;
    let mut sgp = Sgp::new(&adapter);
    let base = sgp.ok("reader", "head", json!({}))["commit_id"].clone();

    // Two agents race on `Money`; another edits `Ledger` (disjoint).
    let tx_a = sgp.begin("agent-a");
    let tx_b = sgp.begin("agent-b");
    let tx_c = sgp.begin("agent-c");
    let new_money = money_with_subtracting();
    sgp.write("agent-a", tx_a, "swift_money", &new_money);
    sgp.write(
        "agent-b",
        tx_b,
        "swift_money",
        &decl(&fixture(MODEL), "public struct Money").replace("currency mismatch", "mismatch"),
    );
    let ledger = decl(&fixture(MODEL), "public actor Ledger").replace(
        "    public var balance",
        "    public var count: Int {\n        entries.count\n    }\n\n    public var balance",
    );
    sgp.write("agent-c", tx_c, "swift_ledger", &ledger);

    sgp.ok(
        "agent-a",
        "commit",
        json!({ "tx_id": tx_a, "message": "Money.subtracting" }),
    );
    let (ok, err) = sgp.tool(
        "agent-b",
        "commit",
        json!({ "tx_id": tx_b, "message": "racing Money edit" }),
    );
    assert!(
        !ok,
        "a concurrent write to the same Swift symbol must not commit: {err}"
    );
    sgp.ok("agent-b", "abort", json!({ "tx_id": tx_b }));

    // Disjoint Swift edit: rebase onto the new HEAD, then commit.
    sgp.ok("agent-c", "rebase_tx", json!({ "tx_id": tx_c }));
    sgp.ok(
        "agent-c",
        "commit",
        json!({ "tx_id": tx_c, "message": "Ledger.count" }),
    );

    let head = sgp.ok("reader", "head", json!({}))["commit_id"].clone();
    assert_ne!(head, base);
    let body_of = |sgp: &mut Sgp<'_>, sid: &str| {
        sgp.ok("reader", "read_symbol", json!({ "symbol_id": sid }))["symbol"]["body"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(body_of(&mut sgp, "swift_money"), new_money);
    assert_eq!(body_of(&mut sgp, "swift_ledger"), ledger);

    // Callers of `Money` span all three targets (Core, App, CoreTests).
    let callers: BTreeSet<String> =
        sgp.ok("reader", "callers", json!({ "symbol_id": "swift_money" }))["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["symbol_id"].as_str().unwrap().to_string())
            .collect();
    for caller in [
        "swift_percent_discount",
        "swift_sample_app",
        "swift_model_tests",
        "swift_checkout_tests",
    ] {
        assert!(
            callers.contains(caller),
            "callers(Money) lacks {caller}: {callers:?}"
        );
    }
}

#[test]
fn swift_adapter_impacted_tests_are_sound_for_swift_seeds() {
    let adapter = SwiftStandIn;
    let mut sgp = Sgp::new(&adapter);
    let all_tests = ["swift_model_tests", "swift_checkout_tests"];

    // Core model edit: both XCTest and Swift Testing suites are reverse-reachable.
    let tx = sgp.begin("agent");
    sgp.write("agent", tx, "swift_money", &money_with_subtracting());
    let plan = sgp.impacted("agent", json!({ "tx_id": tx }));
    assert_sound(&plan, &all_tests, "edit Money");
    assert!(
        plan["visited_symbols"].as_u64().unwrap() >= 8,
        "BFS must reach the Core, App and test symbols: {plan}"
    );
    sgp.ok("agent", "abort", json!({ "tx_id": tx }));

    // Extension seed (`Array.total()`): reached through the `Ledger` actor and both suites.
    let plan = sgp.impacted(
        "reader",
        json!({ "ref": "main", "symbol_ids": ["swift_array_total"] }),
    );
    assert_sound(&plan, &all_tests, "seed Array.total()");

    // `@Sendable` tax closure in the executable target: no test reaches it, so a narrowed plan
    // must select NO Swift test (or fall back).
    let plan = sgp.impacted(
        "reader",
        json!({ "ref": "main", "symbol_ids": ["swift_sales_tax"] }),
    );
    if plan["fallback_to_full"].as_bool() != Some(true) {
        assert!(
            selected(&plan).is_empty(),
            "salesTax selected a test: {plan}"
        );
    }

    // Seeds inside the test file itself.
    let plan = sgp.impacted(
        "reader",
        json!({ "ref": "main", "symbol_ids": ["swift_model_tests_ext"] }),
    );
    assert_sound(&plan, &["swift_model_tests"], "seed extension ModelTests");
    let plan = sgp.impacted(
        "reader",
        json!({ "ref": "main", "symbol_ids": ["swift_checkout_tests"] }),
    );
    assert_sound(&plan, &["swift_checkout_tests"], "seed CheckoutTests");

    // `Package.swift` is a build input of every target: always a full run, naming the file.
    let tx = sgp.begin("agent");
    let manifest = decl(&fixture(MANIFEST), "let package = Package(")
        .replace("name: \"SamplePkg\"", "name: \"SamplePkg2\"");
    sgp.write("agent", tx, "swift_manifest", &manifest);
    let plan = sgp.impacted("agent", json!({ "tx_id": tx }));
    assert_eq!(plan["fallback_to_full"], json!(true), "{plan}");
    assert!(
        plan["fallback_reason"]
            .as_str()
            .unwrap()
            .contains("Package.swift"),
        "{plan}"
    );
    sgp.ok("agent", "abort", json!({ "tx_id": tx }));
}

/// The fixture snapshot plus an unrelated Rust crate with one `#[cfg(test)] mod tests`, so the
/// snapshot holds a classified (`cargo`) test besides the Swift ones.
fn mixed_rust_and_swift_snapshot() -> Snapshot {
    let base = fixture_snapshot();
    let mut symbols: BTreeMap<SymbolId, SymbolVersion> = base
        .live_symbols()
        .map(|(id, sv)| (id.clone(), sv.clone()))
        .collect();
    let mut containers: BTreeMap<ContainerId, Container> = base
        .containers
        .iter()
        .map(|(id, c)| (id.clone(), c.clone()))
        .collect();
    let cid = "ctr_rs_billing_lib".to_string();
    let mut c = Container::new(
        cid.as_str(),
        "rust",
        "module",
        "crates/billing/src/lib.rs",
        false,
    );
    c.members = vec!["rs_billing_tests".to_string()];
    c.rehash();
    containers.insert(cid.clone(), c);
    let body = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn rounds_cents() {\n        assert_eq!(1 + 1, 2);\n    }\n}\n";
    let mut sv = SymbolVersion {
        symbol_id: "rs_billing_tests".into(),
        alive: true,
        language: "rust".into(),
        kind: "module".into(),
        display_name: "tests".into(),
        namespace: "type".into(),
        container_id: cid,
        parent_id: None,
        visibility: "private".into(),
        contract: Contract::new("rust", "mod tests"),
        body: body.into(),
        doc: String::new(),
        refs: BTreeSet::new(),
        order_rank: 1024,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    symbols.insert("rs_billing_tests".into(), sv);
    let mut snap = Snapshot::from_maps(symbols, containers);
    snap.compute_id();
    snap
}

/// Regression: in a polyglot snapshot that ALSO holds classified (Rust) tests, an edit reaching
/// only Swift tests must select those Swift tests under the `swift` runner. Before Swift test
/// classification, the plan narrowed to NO test without falling back (the "no test symbols"
/// fail-safe only fires when the snapshot has no classified test at all), silently dropping the
/// impacted `ModelTests` / `CheckoutTests`.
#[test]
fn swift_adapter_mixed_rust_and_swift_snapshot_selects_swift_tests() {
    let adapter = SwiftStandIn;
    let mut sgp = Sgp::with_snapshot(&adapter, mixed_rust_and_swift_snapshot());

    // The Rust test is classified on its own (`cargo`), so the snapshot is never test-free.
    let plan = sgp.impacted(
        "reader",
        json!({ "ref": "main", "symbol_ids": ["rs_billing_tests"] }),
    );
    assert_eq!(plan["fallback_to_full"], json!(false), "{plan}");
    assert_eq!(selected(&plan), BTreeSet::from(["rs_billing_tests".into()]));

    let tx = sgp.begin("agent");
    sgp.write("agent", tx, "swift_money", &money_with_subtracting());
    let plan = sgp.impacted("agent", json!({ "tx_id": tx }));
    assert_eq!(
        plan["fallback_to_full"],
        json!(false),
        "edit Money must narrow, not fall back: {plan}"
    );
    let got = selected(&plan);
    for t in ["swift_model_tests", "swift_checkout_tests"] {
        assert!(
            got.contains(t),
            "edit Money dropped Swift test `{t}`: {plan}"
        );
    }
    assert!(
        !got.contains("rs_billing_tests"),
        "edit Money selected the unrelated Rust test: {plan}"
    );
    for t in plan["tests"].as_array().unwrap() {
        assert_eq!(t["runner"], json!("swift"), "{t}");
    }
    assert_eq!(
        plan["suggested_filters"]["swift"],
        json!(["--filter", "CheckoutTests|ModelTests"]),
        "{plan}"
    );
    assert!(plan["suggested_filters"].get("cargo").is_none(), "{plan}");

    // `run_tests(impacted_only)` narrows `swift test` to exactly those suites.
    let typed: ImpactTestPlan = serde_json::from_value(plan.clone()).unwrap();
    let spec = TestRunSpec::new("swift", vec!["test".into()], None, None);
    let (narrowed, run) = apply_impact_plan_in(spec, &typed, None);
    assert_eq!(
        narrowed.args,
        ["test", "--filter", "CheckoutTests|ModelTests"],
        "{:?}",
        run.note
    );
    assert_eq!(
        run.tests,
        Some(vec!["CheckoutTests".to_string(), "ModelTests".to_string()])
    );
    sgp.ok("agent", "abort", json!({ "tx_id": tx }));
}

fn swift_test(id: &str, kind: &str, name: &str) -> ImpactedTest {
    ImpactedTest {
        symbol_id: id.into(),
        name: name.into(),
        kind: kind.into(),
        language: "swift".into(),
        container_id: ctr_id(TESTS),
        path: repo_path(TESTS),
        runner: "xcode".into(),
        filters: vec![name.into()],
        depth: 1,
    }
}

#[test]
fn swift_adapter_xcodebuild_narrows_to_core_tests_target() {
    let plan = ImpactTestPlan {
        tests: vec![
            swift_test("swift_checkout_tests", "struct", "CheckoutTests"),
            swift_test(
                "swift_model_tests",
                "method",
                "ModelTests.testLedgerBalance",
            ),
        ],
        visited_symbols: 9,
        ..ImpactTestPlan::default()
    };
    let spec = |command: &str, args: &[&str]| {
        TestRunSpec::new(
            command,
            args.iter().map(|a| (*a).to_string()).collect(),
            None,
            None,
        )
    };

    let base = [
        "test",
        "-scheme",
        "SamplePkg-Package",
        "-destination",
        "platform=macOS",
    ];
    let (narrowed, run) = apply_impact_plan_in(spec("xcodebuild", &base), &plan, None);
    let mut expected: Vec<String> = base.iter().map(|a| (*a).to_string()).collect();
    expected.push("-only-testing:CoreTests/CheckoutTests".into());
    expected.push("-only-testing:CoreTests/ModelTests/testLedgerBalance".into());
    assert_eq!(narrowed.args, expected, "{:?}", run.note);
    assert_eq!(
        run.tests.unwrap(),
        vec![
            "CoreTests/CheckoutTests".to_string(),
            "CoreTests/ModelTests/testLedgerBalance".to_string(),
        ]
    );

    // A fallen-back plan runs the full command, unchanged.
    let fallen = ImpactTestPlan {
        fallback_to_full: true,
        fallback_reason: Some("touched `Package.swift`".into()),
        ..plan.clone()
    };
    let (full, run) = apply_impact_plan_in(spec("xcodebuild", &base), &fallen, None);
    assert_eq!(full.args, base.to_vec());
    assert!(run.tests.is_none());
    assert!(run.note.unwrap().contains("Package.swift"));

    // `swift test` is narrowed only by an explicit `--filter` naming the impacted tests;
    // otherwise it runs in full. It must never drop an impacted suite.
    let (swift, run) = apply_impact_plan_in(spec("swift", &["test"]), &plan, None);
    if let Some(tests) = run.tests {
        assert!(
            swift.args.iter().any(|a| a.starts_with("--filter")),
            "{swift:?}"
        );
        let joined = swift.args.join(" ");
        for suite in ["CheckoutTests", "ModelTests"] {
            assert!(
                joined.contains(suite),
                "{suite} dropped: {joined} / {tests:?}"
            );
        }
    } else {
        assert_eq!(swift.args, vec!["test".to_string()]);
    }
}

/// `swift --version` succeeds: a Swift toolchain is installed.
fn swift_toolchain() -> Option<String> {
    let out = sace_host::command("swift").arg("--version").output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == ".build" || name == ".swiftpm" {
            continue;
        }
        let dest = to.join(&name);
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &dest);
        } else {
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

#[test]
fn swift_adapter_live_toolchain_builds_tests_and_imports_fixture() {
    let Some(version) = swift_toolchain() else {
        eprintln!("SKIP swift_adapter live checks: no `swift` toolchain on PATH");
        return;
    };
    eprintln!("swift toolchain: {version}");
    let scratch = std::env::temp_dir().join(format!("sace_swift_{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&scratch);
    copy_tree(&fixture_dir(), &scratch);

    let run = |args: &[&str]| {
        let out = sace_host::command("swift")
            .args(args)
            .current_dir(&scratch)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "`swift {}` failed:\n{}\n{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    run(&["build"]);
    let app = run(&["run", "App"]);
    assert!(app.contains("TOTAL 97.20 USD"), "{app}");
    run(&["test"]);

    let adapter_bin = std::env::var_os("SACE_SWIFT_ADAPTER").map_or_else(
        || workspace_root().join("adapters/swift/.build/release/sace-adapter-swift"),
        PathBuf::from,
    );
    if adapter_bin.is_file() {
        let adapter = StdioAdapter::spawn(
            "swift",
            SoundnessMode::StaticSound,
            adapter_bin.to_str().unwrap(),
            &[],
        )
        .expect("spawn sace-adapter-swift");
        let snap = adapter.import_repo(scratch.to_str().unwrap()).unwrap();
        let names: BTreeSet<&str> = snap
            .live_symbols()
            .filter(|(_, sv)| sv.language == "swift")
            .map(|(_, sv)| sv.display_name.as_str())
            .collect();
        for name in [
            "Money",
            "Ledger",
            "PriceRule",
            "checkoutTotal",
            "ModelTests",
            "CheckoutTests",
        ] {
            assert!(
                names.iter().any(|n| n.contains(name)),
                "real Swift adapter did not import `{name}`: {names:?}"
            );
        }
    } else {
        eprintln!(
            "SKIP swift_adapter sidecar import: {} not built (set SACE_SWIFT_ADAPTER)",
            adapter_bin.display()
        );
    }
    let _ = fs::remove_dir_all(&scratch);
}
