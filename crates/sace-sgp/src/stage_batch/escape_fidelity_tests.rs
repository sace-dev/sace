//! Issue #66 regression guards: symbol bodies carrying escape sequences round-trip
//! byte-for-byte through every staging tool, `stage_batch`, the JSON-RPC wire and the reads.
//!
//! `sace-sgp` never unescapes a body: tool arguments are decoded exactly once, by `serde_json`
//! at the JSON-RPC boundary, and stored verbatim. The decoding reported in #66 happens in the
//! agent's tool-argument layer before the request is serialized; a correctly escaped wire
//! string is preserved (`json_rpc_wire_round_trip_is_byte_exact`).
//!
//! Fixtures are assembled from [`BS`] instead of being typed as backslash escapes in this
//! source, so a decoder in the authoring channel cannot silently turn them into the characters
//! they denote (which would make every assertion vacuous);
//! `fixtures_are_ascii_escapes_not_decoded_chars` pins their exact bytes.

use crate::{SgpServer, ToolRequest, ToolResponse};
use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, SoundnessMode};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// One ASCII backslash (`0x5c`).
const BS: char = '\\';
/// U+00E9, what a lone backslash-u-`00e9` escape decodes to.
const E_ACUTE: char = '\u{e9}';

/// The 6 ASCII bytes backslash, `u`, `0`, `0`, `e`, `9`.
fn u4() -> String {
    format!("{BS}u00e9")
}

/// `(label, exact text)` of every escape form #66 names, plus real CR LF and U+00E9.
fn escape_forms() -> Vec<(&'static str, String)> {
    vec![
        ("u4", u4()),
        ("u_braced", format!("{BS}u{{00e9}}")),
        ("escaped_backslash_u4", format!("{BS}{}", u4())),
        ("surrogate_pair", format!("{BS}ud83d{BS}ude00")),
        ("hex_x1b", format!("{BS}x1b")),
        ("lf_escape", format!("{BS}n")),
        ("crlf_escape", format!("{BS}r{BS}n")),
        ("escaped_quote", format!("{BS}{}", '"')),
        ("raw_string", format!("r#{q}{}{q}#", u4(), q = '"')),
        ("real_crlf", "\r\n".to_string()),
        ("real_e_acute", E_ACUTE.to_string()),
    ]
}

/// Every escape form in one body; `MARK` is a unique `replace_in_symbol` target.
fn fixture_body(name: &str) -> String {
    let forms: Vec<String> = escape_forms().into_iter().map(|(_, text)| text).collect();
    format!("fn {name}() {{ MARK; {} }}", forms.join(" | "))
}

/// Accept-everything adapter: byte fidelity of the tool layer, not validation, is under test.
#[derive(Debug)]
struct OpenAdapter;

impl LanguageAdapter for OpenAdapter {
    fn language(&self) -> &'static str {
        "mock"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Compatible
        }
    }
    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("projection not needed".into())
    }
}

fn symbol(id: &str, name: &str, order_rank: u64) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "mock".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: "ctr_demo".into(),
        parent_id: None,
        visibility: "exported".into(),
        body: format!("fn {name}() {{}}"),
        doc: String::new(),
        contract: Contract::new("mock", format!("fn {name}()")),
        refs: BTreeSet::new(),
        order_rank,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    sv
}

/// `main` holds `ctr_demo` with `sym_a` and `sym_b`.
fn harness() -> (SgpServer, MemoryStore) {
    let mut ctr = Container::new("ctr_demo", "mock", "module", "src/demo.mock", false);
    ctr.members = vec!["sym_a".into(), "sym_b".into()];
    ctr.rehash();
    let snap = Snapshot::from_maps(
        BTreeMap::from([
            ("sym_a".into(), symbol("sym_a", "a", 0)),
            ("sym_b".into(), symbol("sym_b", "b", 1)),
        ]),
        BTreeMap::from([("ctr_demo".into(), ctr)]),
    );
    let (store, _root) = MemoryStore::init_with_root(snap, "main");
    (SgpServer::new(2, 10), store)
}

fn call(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    tool: &str,
    params: Value,
) -> ToolResponse {
    let req = ToolRequest {
        session_id: "s".into(),
        tool: tool.into(),
        params,
    };
    server.handle(store, &OpenAdapter, &req)
}

fn ok(server: &mut SgpServer, store: &mut MemoryStore, tool: &str, params: Value) -> Value {
    let resp = call(server, store, tool, params);
    assert!(resp.ok, "{tool}: {}", resp.result);
    resp.result
}

fn begin(server: &mut SgpServer, store: &mut MemoryStore) -> u64 {
    ok(server, store, "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .expect("tx_id")
}

/// The body `read_symbol` returns: from open tx `tx` (`Some`) or from `main` (`None`).
fn body(server: &mut SgpServer, store: &mut MemoryStore, sid: &str, tx: Option<u64>) -> String {
    let params = match tx {
        Some(tx_id) => json!({ "symbol_id": sid, "tx_id": tx_id }),
        None => json!({ "symbol_id": sid, "ref": "main" }),
    };
    ok(server, store, "read_symbol", params)["symbol"]["body"]
        .as_str()
        .expect("body")
        .to_string()
}

/// One `tools/call`, serialized to wire text and parsed back exactly like a transport does.
fn rpc_call(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    tool: &str,
    arguments: &Value,
) -> Value {
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    let wire = serde_json::to_string(&request).expect("encode request");
    let msg: Value = serde_json::from_str(&wire).expect("decode request");
    let reply = server
        .handle_jsonrpc(store, &OpenAdapter, "s", &msg)
        .expect("reply");
    let reply_wire = serde_json::to_string(&reply).expect("encode reply");
    let reply: Value = serde_json::from_str(&reply_wire).expect("decode reply");
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    let resp: Value = serde_json::from_str(text).expect("tool response JSON");
    assert_eq!(resp["ok"], json!(true), "{tool}: {resp}");
    resp["result"].clone()
}

#[test]
fn fixtures_are_ascii_escapes_not_decoded_chars() {
    assert_eq!(u4().as_bytes(), [0x5c, 0x75, 0x30, 0x30, 0x65, 0x39]);
    assert_eq!(E_ACUTE.to_string().as_bytes(), [0xc3, 0xa9]);
    for (label, text) in escape_forms() {
        match label {
            "real_crlf" => assert_eq!(text.as_bytes(), [0x0d, 0x0a]),
            "real_e_acute" => assert_eq!(text.as_bytes(), [0xc3, 0xa9]),
            _ => {
                assert!(text.is_ascii(), "{label}: {text:?}");
                assert!(text.contains(BS), "{label}: {text:?}");
            }
        }
    }
}

#[test]
fn write_symbol_and_create_symbol_round_trip_every_escape_form() {
    let (mut server, mut store) = harness();
    let tx = begin(&mut server, &mut store);
    for (label, text) in escape_forms() {
        let src = format!("fn a() {{ let _ = {text}; }}");
        let params = json!({ "tx_id": tx, "symbol_id": "sym_a", "body": src });
        ok(&mut server, &mut store, "write_symbol", params);
        let staged = body(&mut server, &mut store, "sym_a", Some(tx));
        assert_eq!(staged, src, "write_symbol {label}");
    }
    let all = fixture_body("fresh");
    let create = json!({
        "tx_id": tx,
        "container_id": "ctr_demo",
        "symbol_id": "sym_new",
        "display_name": "fresh",
        "kind": "function",
        "body": all,
    });
    ok(&mut server, &mut store, "create_symbol", create);
    assert_eq!(body(&mut server, &mut store, "sym_new", Some(tx)), all);
    let last = fixture_body("a");
    let write = json!({ "tx_id": tx, "symbol_id": "sym_a", "body": last });
    ok(&mut server, &mut store, "write_symbol", write);
    let commit = json!({ "tx_id": tx, "message": "issue 66 escapes" });
    ok(&mut server, &mut store, "commit", commit);
    assert_eq!(body(&mut server, &mut store, "sym_a", None), last);
    assert_eq!(body(&mut server, &mut store, "sym_new", None), all);
}

#[test]
fn replace_in_symbol_matches_and_inserts_escapes_literally() {
    let (mut server, mut store) = harness();
    let tx = begin(&mut server, &mut store);
    let quoted = |text: &str| format!("fn a() {{ let s = {q}{text}{q}; }}", q = '"');
    let write = json!({ "tx_id": tx, "symbol_id": "sym_a", "body": quoted(&u4()) });
    ok(&mut server, &mut store, "write_symbol", write);

    // `old` is never normalized: the decoded character does not match the literal escape.
    let decoded = E_ACUTE.to_string();
    let params = json!({ "tx_id": tx, "symbol_id": "sym_a", "old": decoded, "new": "x" });
    let miss = call(&mut server, &mut store, "replace_in_symbol", params);
    assert!(!miss.ok, "{}", miss.result);
    assert!(
        miss.result.to_string().contains("found 0"),
        "{}",
        miss.result
    );

    // Escape forms in `old` and `new` are matched and inserted verbatim.
    let new = format!("{BS}x1b{BS}u{{00e9}}{BS}{}{BS}r{BS}n", u4());
    let params = json!({ "tx_id": tx, "symbol_id": "sym_a", "old": u4(), "new": new });
    ok(&mut server, &mut store, "replace_in_symbol", params);
    assert_eq!(
        body(&mut server, &mut store, "sym_a", Some(tx)),
        quoted(&new)
    );

    // And back: the inserted text is itself a literal `old`.
    let params = json!({ "tx_id": tx, "symbol_id": "sym_a", "old": new, "new": u4() });
    ok(&mut server, &mut store, "replace_in_symbol", params);
    assert_eq!(
        body(&mut server, &mut store, "sym_a", Some(tx)),
        quoted(&u4())
    );
    ok(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert_eq!(body(&mut server, &mut store, "sym_a", None), quoted(&u4()));
}

#[test]
fn stage_batch_ops_preserve_every_escape_form() {
    let (mut server, mut store) = harness();
    let tx = begin(&mut server, &mut store);
    let all = fixture_body("fresh");
    let import = format!("use {}", u4());
    let ops = json!([
        { "op": "create_container", "path": "src/esc.mock", "container_id": "ctr_esc" },
        {
            "op": "create_symbol",
            "container_id": "ctr_esc",
            "symbol_id": "sym_new",
            "display_name": "fresh",
            "kind": "function",
            "body": all,
        },
        { "op": "write_symbol", "symbol_id": "sym_a", "body": fixture_body("a") },
        { "op": "replace_in_symbol", "symbol_id": "sym_a", "old": "MARK", "new": u4() },
        { "op": "update_container_imports", "container_id": "ctr_esc", "add": [import] },
    ]);
    let batch = json!({ "tx_id": tx, "ops": ops });
    let r = ok(&mut server, &mut store, "stage_batch", batch);
    assert_eq!(r["op_count"], json!(5), "{r}");

    let edited = fixture_body("a").replacen("MARK", &u4(), 1);
    assert_eq!(body(&mut server, &mut store, "sym_a", Some(tx)), edited);
    assert_eq!(body(&mut server, &mut store, "sym_new", Some(tx)), all);
    ok(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert_eq!(body(&mut server, &mut store, "sym_a", None), edited);
    assert_eq!(body(&mut server, &mut store, "sym_new", None), all);
    let ctr = ok(
        &mut server,
        &mut store,
        "read_container",
        json!({ "container_id": "ctr_esc" }),
    );
    assert_eq!(ctr["external_imports"], json!([import]), "{ctr}");
}

#[test]
fn json_rpc_wire_round_trip_is_byte_exact() {
    let (mut server, mut store) = harness();
    let tx = begin(&mut server, &mut store);
    let all = fixture_body("a");
    // A correct client escapes the backslash on the wire: two backslashes, then `u00e9`.
    let wire = serde_json::to_string(&json!({ "body": all })).expect("encode");
    assert!(wire.contains(&format!("{BS}{BS}u00e9")), "{wire}");

    let write = json!({ "tx_id": tx, "symbol_id": "sym_a", "body": all });
    rpc_call(&mut server, &mut store, "write_symbol", &write);
    let read = json!({ "symbol_id": "sym_a", "tx_id": tx });
    let staged = rpc_call(&mut server, &mut store, "read_symbol", &read);
    assert_eq!(staged["symbol"]["body"].as_str(), Some(all.as_str()));
    rpc_call(&mut server, &mut store, "commit", &json!({ "tx_id": tx }));
    let read = json!({ "symbol_id": "sym_a" });
    let committed = rpc_call(&mut server, &mut store, "read_symbol", &read);
    assert_eq!(committed["symbol"]["body"].as_str(), Some(all.as_str()));
}

#[test]
fn json_decodes_a_lone_backslash_u_escape_exactly_once() {
    // The JSON boundary decodes the wire once: a lone backslash-u escape on the wire IS the
    // character (the sending client's responsibility, #66); an escaped backslash stays literal.
    let lone: Value =
        serde_json::from_str(&format!(r#"{{"body":"{}"}}"#, u4())).expect("lone escape");
    assert_eq!(lone["body"], json!(E_ACUTE.to_string()));
    let escaped: Value =
        serde_json::from_str(&format!(r#"{{"body":"{BS}{}"}}"#, u4())).expect("escaped");
    assert_eq!(escaped["body"], json!(u4()));
}
