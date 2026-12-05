use super::{
    ContractBinding, ContractRole, DIRECTIVE, parse_bindings, validate_cross_lang_contracts,
};
use crate::graph_audit::{
    CALLS_DIRECTIVE, DYNAMIC_DIRECTIVE, declared_targets, symbol_declared_targets,
};
use sace_model::{Container, Contract, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Expand `@SC` / `@CALLS` / `@DYN` placeholders into the real directive keywords at runtime
/// so test fixtures exercise the exact directive strings byte-for-byte.
fn expand(template: &str) -> String {
    template
        .replace("@SC", DIRECTIVE)
        .replace("@CALLS", CALLS_DIRECTIVE)
        .replace("@DYN", DYNAMIC_DIRECTIVE)
}

fn make_sym(id: &str, language: &str, body: &str) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: language.into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: format!("ctr_{language}"),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(language, id),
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
    sv.rehash();
    sv
}

#[test]
fn strings_and_fixtures_emit_zero_contract_or_audit_directives() {
    let cases: &[(&str, &str, &str)] = &[
        // Rust double-quoted strings (matching mcp_stdio_e2e.rs & polyglot_and_fts_e2e.rs)
        (
            "rs_double_quote_newline",
            "rust",
            r#"fn t() {
    let ts = "export interface ClickEvent {\n  // @SC ClickEvent producer\n  user_id: string;\n}\n";
    let py = "from typing import TypedDict\n# @SC ClickEvent consumer\nclass ClickEvent:\n    pass\n";
    let bad = "// @SC Q consmer\npub struct Q { pub a: i64 }";
    let spaced = "// @SC  Q producer\npub struct Q { pub a: i64 }";
    let fmt = format!("// @SC {contract} producer\npub struct {contract} {{}}");
    let url = "https://example.com // @SC UrlBad producer";
    let esc = "quote \" // @SC EscBad producer \" end";
    let calls = "call(dispatch) # @CALLS helper # @DYN on_event";
    let _ = (ts, py, bad, spaced, fmt, url, esc, calls);
}"#,
        ),
        // Rust raw strings (r"...", r#"..."#, r##"..."##, br#"..."#, cr#"..."#)
        (
            "rs_raw_strings",
            "rust",
            concat!(
                "const BACKEND_LIB_RS: &str = r\"//! Pricing backend\n",
                "// @SC QuoteResponse producer\n",
                "pub struct QuoteResponse { pub quote_id: String }\n",
                "\";\n",
                "const WEB_API_TS: &str = r#\"export interface QuoteResponse {\n",
                "  // @SC QuoteResponse consumer\n",
                "  /* @SC BadRole oops */\n",
                "  quote_id: string;\n",
                "}\"#;\n",
                "const ANALYTICS_PY: &str = r##\"# @SC QuoteResponse consumer\n",
                "# @CALLS secret_fn\n",
                "\"##;\n",
                "const RAW_BYTES: &[u8] = br#\"// @SC BytesBad producer\n",
                "// @DYN dyn_bytes\"#;\n",
                "const RAW_CSTR: &std::ffi::CStr = cr#\"// @SC CStrBad producer\"#;\n",
            ),
        ),
        // Rust attributes, lifetimes, char literals, raw identifiers
        (
            "rs_attrs_lifetimes_and_raw_idents",
            "rust",
            r#"#[cfg(test)]
#![allow(dead_code)]
#[doc = "// @SC AttrDocBad producer"]
#[test]
fn with_lifetimes<'a, 'b>(x: &'a str, y: &'b str) {
    let r#type = "// @SC RawIdentBad producer";
    let q = '"';
    let s = "// @SC AfterCharBad producer";
    let _ = (x, y, r#type, q, s);
}"#,
        ),
        // TS/JS single, double, backtick templates, decrement ops, private fields
        (
            "ts_strings_and_templates",
            "typescript",
            concat!(
                "function fixture(n: number) {\n",
                "  const a = '// @SC SingleBad producer';\n",
                "  const b = 'it\\'s // @SC EscSingleBad producer';\n",
                "  const c = \"/* @SC DoubleBad consumer */\";\n",
                "  const d = `header ${fn(\"}\")} // @SC TplBad producer\n",
                "    # @CALLS tpl_call\n",
                "    // @DYN tpl_dyn`;\n",
                "  for (let i = n; i--; ) { const e = \"// @SC DecBad\"; }\n",
                "  const f = --n + \"// @SC PreDecBad\";\n",
                "  const g = this.#secret + \"// @SC PrivBad\";\n",
                "  return [a, b, c, d, f, g];\n",
                "}\n",
            ),
        ),
        // Python single, double, and triple-quoted strings
        (
            "py_strings_and_triple_quotes",
            "python",
            concat!(
                "def fixture():\n",
                "    a = '# @SC PySingleBad consumer'\n",
                "    b = \"# @SC PyDoubleBad consumer\"\n",
                "    c = \"\"\"\n",
                "    # @SC PyTripleDoubleBad producer\n",
                "    # @CALLS py_triple_call\n",
                "    \"\"\"\n",
                "    d = '''\n",
                "    # @SC PyTripleSingleBad consumer\n",
                "    # @DYN py_triple_dyn\n",
                "    '''\n",
                "    e = r\"\"\"# @SC PyRawTripleBad producer\"\"\"\n",
                "    return (a, b, c, d, e)\n",
            ),
        ),
        // Prose comments mentioning directives in inline backticks (polyglot_and_fts_e2e.rs:834)
        (
            "prose_backticked_comment",
            "rust",
            concat!(
                "fn doc_comment_prose() {\n",
                "    // Spacing is strict (the store-side peer lookup greps the literal `@SC <Name>`),\n",
                "    // `@CALLS helper` keeps `helper` reachable from `router`.\n",
                "    // Mentioning \"@DYN dyn_target\" in quotes is prose.\n",
                "}\n",
            ),
        ),
    ];

    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for &(id, lang, template) in cases {
        let body = expand(template);
        let sv = make_sym(id, lang, &body);
        let (bindings, malformed) = parse_bindings(&sv);
        assert!(
            bindings.is_empty() && malformed.is_empty(),
            "{id}: unexpected bindings={bindings:?} malformed={malformed:?}"
        );
        let audit = symbol_declared_targets(&sv);
        assert!(audit.is_empty(), "{id}: unexpected audit targets={audit:?}");
        ids.insert(sv.symbol_id.clone());
        containers
            .entry(sv.container_id.clone())
            .or_insert_with(|| {
                Container::new(
                    sv.container_id.clone(),
                    sv.language.clone(),
                    "module",
                    format!("{}.src", sv.container_id),
                    false,
                )
            })
            .members
            .push(sv.symbol_id.clone());
        symbols.insert(sv.symbol_id.clone(), sv);
    }
    let snap = Snapshot::from_maps(symbols, containers);
    assert_eq!(validate_cross_lang_contracts(&snap, &ids), Ok(()));
}

#[test]
fn real_comment_directives_parse_across_styles_and_tricky_neighbors() {
    // Line comment after Rust lifetimes, escaped-backslash string, char literal, and #[test]
    let rs_body = expand(concat!(
        "#[test]\n",
        "pub struct Order<'a> {\n",
        "    // @SC Order producer\n",
        "    pub label: &'a str,\n",
        "}\n",
        "fn after_tokens<'a, 'b>(x: &'a str, y: &'b str) {\n",
        "    let a = \"trailing\\\\\"; // @SC AfterEsc consumer\n",
        "    let c = '\"'; /* @SC AfterChar producer */\n",
        "    let d = '\\''; /* outer /* @SC Nested consumer */ end */\n",
        "    'outer: loop { break 'outer; } // @CALLS loop_helper\n",
        "}\n",
    ));
    let rs = make_sym("rs_real", "rust", &rs_body);
    let (bindings, malformed) = parse_bindings(&rs);
    assert!(malformed.is_empty(), "{malformed:?}");
    assert_eq!(
        bindings,
        vec![
            ContractBinding {
                name: "AfterChar".into(),
                role: ContractRole::Producer,
                line: 8,
            },
            ContractBinding {
                name: "AfterEsc".into(),
                role: ContractRole::Consumer,
                line: 7,
            },
            ContractBinding {
                name: "Nested".into(),
                role: ContractRole::Consumer,
                line: 9,
            },
            ContractBinding {
                name: "Order".into(),
                role: ContractRole::Producer,
                line: 3,
            },
        ]
    );
    assert_eq!(declared_targets(&rs.body), BTreeSet::from(["loop_helper"]));

    // Multi-line block comment, Python `#`, SQL `--`, HTML `<!-- -->`
    let multi_body = expand(concat!(
        "export interface Multi {\n",
        "  /*\n",
        "   * @SC MultiBlock consumer\n",
        "   */\n",
        "  # @SC PyHash consumer\n",
        "  -- @SC SqlDash producer\n",
        "  <!-- @SC HtmlComment -->\n",
        "}\n",
    ));
    let multi = make_sym("multi_real", "typescript", &multi_body);
    let (bindings, malformed) = parse_bindings(&multi);
    assert!(malformed.is_empty(), "{malformed:?}");
    assert_eq!(
        bindings,
        vec![
            ContractBinding {
                name: "HtmlComment".into(),
                role: ContractRole::Producer,
                line: 7,
            },
            ContractBinding {
                name: "MultiBlock".into(),
                role: ContractRole::Consumer,
                line: 3,
            },
            ContractBinding {
                name: "PyHash".into(),
                role: ContractRole::Consumer,
                line: 5,
            },
            ContractBinding {
                name: "SqlDash".into(),
                role: ContractRole::Producer,
                line: 6,
            },
        ]
    );

    // Audit directives in `sv.doc` still work, while backticked mentions in `sv.doc` do not.
    let mut with_doc = make_sym("doc_audit", "rust", "fn f() {}");
    with_doc.doc = expand("See `@CALLS ignored_prose`.\n@DYN real_doc_target");
    assert_eq!(
        symbol_declared_targets(&with_doc),
        BTreeSet::from(["real_doc_target"])
    );
}

#[test]
fn directive_scanner_never_panics_on_hostile_input() {
    let deep = expand(&format!("`{}` // @SC Deep producer", "${`".repeat(2000)));
    for raw in [
        "/*/",
        "/* unterminated @SC A producer",
        "\"unterminated \\",
        "r###\"unterminated \"##",
        "\"\"\"unterminated \"\"",
        "'''unterminated ''",
        "'unterminated \\",
        "\"\\é\" // @SC Utf8 producer",
        "'é' // @CALLS utf8_target",
    ] {
        let body = expand(raw);
        let sv = make_sym("h", "rust", &body);
        let _ = parse_bindings(&sv);
        let _ = declared_targets(&body);
    }
    let sv = make_sym("h_deep", "rust", &deep);
    let _ = parse_bindings(&sv);
    let _ = declared_targets(&deep);
}
