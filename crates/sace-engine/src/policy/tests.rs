use super::PolicyContext;
use super::boundaries::{
    extract_import_targets, is_local_or_relative_target, resolve_relative_target, split_segments,
    target_matches_pattern,
};
use super::evaluation::{PolicyEdit, evaluate_stage_policy};
use sace_model::{
    AllowOnlyRule, CallerPolicyScope, Container, Contract, DependencyEdge, EdgeKind,
    ForbidImportRule, RepoPolicy, SealInboundRule, Snapshot, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

fn boundary_edit<'a>(
    path: &'a str,
    after: Option<&'a SymbolVersion>,
    imports: &'a [String],
    dependency_paths: &'a [String],
) -> PolicyEdit<'a> {
    PolicyEdit {
        classify: super::no_test_classification,
        adapter: None,
        path,
        before: None,
        after,
        imports,
        dependency_paths,
        resolved_refs: &[],
    }
}

fn sample_symbol(id: &str, container_id: &str, refs: &[(&str, EdgeKind)]) -> SymbolVersion {
    let mut set = BTreeSet::new();
    for (to, kind) in refs {
        set.insert(DependencyEdge {
            kind: kind.clone(),
            to: (*to).into(),
        });
    }
    let mut sym = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "text".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: container_id.into(),
        parent_id: None,
        visibility: "private".into(),
        body: format!("fn {id}() {{}}"),
        doc: String::new(),
        contract: Contract::new("text", ""),
        refs: set,
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sym.rehash();
    sym
}

#[test]
fn segment_boundary_matching_avoids_partial_identifier_false_positives() {
    assert_eq!(split_segments("infra/db.rs"), vec!["infra", "db", "rs"]);
    assert_eq!(split_segments("crate::db::x"), vec!["crate", "db", "x"]);
    assert_eq!(
        split_segments("\\App\\Infrastructure\\Db"),
        vec!["App", "Infrastructure", "Db"]
    );
    assert_eq!(split_segments("node:util"), vec!["node:", "util"]);
    assert_eq!(split_segments("./types"), vec![".", "types"]);
    assert_eq!(split_segments("../infra/db"), vec!["..", "infra", "db"]);
    assert_eq!(split_segments("..infra.db"), vec!["..", "infra", "db"]);

    for (target, pattern, expected) in [
        ("infra", "infra", true),
        ("infra/db", "infra", true),
        ("infra::db", "infra", true),
        ("infra.db", "infra", true),
        ("infra\\db", "infra", true),
        ("infra/db.rs", "infra", true),
        ("infrastructure", "infra", false),
        ("infrastructure/db", "infra", false),
        ("infra_utils::pool", "infra", false),
        ("infra-core/db", "infra", false),
        ("App\\Infrastructure\\Db", "App\\Infrastructure", true),
        ("\\App\\Infrastructure\\Db", "App\\Infrastructure", true),
        ("App\\Infrastructure\\Db", "App/Infrastructure", true),
        (
            "App\\InfrastructureLegacy\\Db",
            "App\\Infrastructure",
            false,
        ),
        ("node:util", "node:", true),
        ("node:fs/promises", "node:fs", true),
        ("node:fs_extra", "node:fs", false),
        ("node", "node:", false),
        ("node_util", "node:", false),
        ("@scope/pkg/sub", "@scope/pkg", true),
        ("@scope/pkg-extra/sub", "@scope/pkg", false),
        ("./zod", "zod", false),
        ("src/infra/db.rs", "src/infra/**", true),
        ("src/infrastructure/db.rs", "src/infra/**", false),
        ("crate::db::x", "crate::db", true),
        ("crate::db_mock::x", "crate::db", false),
        ("db/client.rs", "", false),
    ] {
        assert_eq!(
            target_matches_pattern("src/domain/order.rs", target, pattern),
            expected,
            "target={target:?} pattern={pattern:?}"
        );
    }
}

#[test]
fn grouped_braces_backslash_namespaces_and_import_forms_expand_cleanly() {
    assert_eq!(
        extract_import_targets("use crate::{db::x, auth::y};"),
        vec!["crate::db::x", "crate::auth::y"]
    );
    assert_eq!(
        extract_import_targets("use crate::infra::{self, db::{connect, Pool as P}, cache};"),
        vec![
            "crate::infra",
            "crate::infra::db::connect",
            "crate::infra::db::Pool",
            "crate::infra::cache",
        ]
    );
    assert_eq!(
        extract_import_targets("use crate::{\n    db::x,\n    auth::y,\n};"),
        vec!["crate::db::x", "crate::auth::y"]
    );
    assert_eq!(
        extract_import_targets("use App\\Infrastructure\\Db as Database;"),
        vec!["App\\Infrastructure\\Db"]
    );
    assert_eq!(
        extract_import_targets("use App\\Infra\\{Db, Cache\\Redis as R};"),
        vec!["App\\Infra\\Db", "App\\Infra\\Cache\\Redis"]
    );
    assert_eq!(
        extract_import_targets("import { z } from \"zod\";"),
        vec!["zod"]
    );
    assert_eq!(
        extract_import_targets("from app.infra.db import connect, Pool as P"),
        vec!["app.infra.db.connect", "app.infra.db.Pool"]
    );
    assert_eq!(
        extract_import_targets("from . import helper"),
        vec![".helper"]
    );
    assert_eq!(
        extract_import_targets("from ..infra import db"),
        vec!["..infra.db"]
    );
    assert_eq!(
        extract_import_targets("#[cfg(feature = \"sqlite\")]\nuse rusqlite::Connection;"),
        vec!["rusqlite::Connection"]
    );
    assert_eq!(
        extract_import_targets("/* Copyright header */\n// @ts-check\n#!/usr/bin/env node"),
        Vec::<String>::new()
    );
    assert_eq!(
        extract_import_targets("#include <sys/types.h>"),
        vec!["sys/types.h"]
    );
    assert_eq!(
        extract_import_targets("import (\n    \"fmt\"\n    db \"github.com/org/infra/db\"\n)"),
        vec!["fmt", "github.com/org/infra/db"]
    );
    let deep = format!("use a::{}b{}", "{".repeat(64), "}".repeat(64));
    assert!(!extract_import_targets(&deep).is_empty());
    assert!(!extract_import_targets("use crate::{db::x").is_empty());
}

#[test]
fn relative_resolution_and_local_scope_detect_escapes() {
    assert_eq!(
        resolve_relative_target("src/domain/order.ts", "./types.ts").as_deref(),
        Some("src/domain/types.ts")
    );
    assert_eq!(
        resolve_relative_target("src/domain/order.ts", "../infra/db").as_deref(),
        Some("src/infra/db")
    );
    assert_eq!(
        resolve_relative_target("src/domain/order.py", "..infra.db").as_deref(),
        Some("src/infra/db")
    );
    assert_eq!(resolve_relative_target("order.ts", "../escape"), None);

    let from = vec!["src/domain/**".to_string()];
    assert!(is_local_or_relative_target(
        "src/domain/order.ts",
        &from,
        "./types"
    ));
    assert!(is_local_or_relative_target(
        "src/domain/sub/order.ts",
        &from,
        "../types"
    ));
    assert!(!is_local_or_relative_target(
        "src/domain/order.ts",
        &from,
        "../infra/db"
    ));
    assert!(is_local_or_relative_target(
        "src/domain/order.py",
        &from,
        ".local"
    ));
    assert!(!is_local_or_relative_target(
        "src/domain/order.py",
        &from,
        "..infra.db"
    ));
    assert!(is_local_or_relative_target(
        "src/domain/order.rs",
        &from,
        "self::helper"
    ));
    assert!(is_local_or_relative_target(
        "src/domain/order.rs",
        &from,
        "super::money"
    ));
    assert!(!is_local_or_relative_target(
        "src/domain/order.rs",
        &from,
        "super::super::infra"
    ));
    assert!(!is_local_or_relative_target(
        "src/domain/mod.rs",
        &from,
        "super::infra"
    ));
    assert!(is_local_or_relative_target(
        "src/domain/order.rs",
        &from,
        "src/domain/money.rs"
    ));
    assert!(!is_local_or_relative_target(
        "src/domain/order.rs",
        &from,
        "src/infra/db.rs"
    ));
}

#[test]
fn forbid_imports_handles_exclude_segment_boundaries_braces_backslashes_and_diagnostics() {
    let policy = RepoPolicy {
        forbid_imports: vec![ForbidImportRule {
            id: "no-infra".into(),
            from: vec!["src/domain/**".into()],
            exclude: vec!["src/domain/tests/**".into()],
            to: vec![
                "infra".into(),
                "crate::db".into(),
                "App\\Infrastructure".into(),
            ],
        }],
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();

    let allowed_imports = vec![
        "use infrastructure::pool;".to_string(),
        "use crate::db_mock::Client;".to_string(),
        "use App\\InfrastructureLegacy\\Repo;".to_string(),
    ];
    let allowed = boundary_edit("src/domain/order.rs", None, &allowed_imports, &[]);
    assert!(evaluate_stage_policy(&policy, &caller, &allowed).is_ok());

    let grouped_imports = vec!["use crate::{auth::y, db::x};".to_string()];
    let grouped = boundary_edit("src/domain/order.rs", None, &grouped_imports, &[]);
    let err = evaluate_stage_policy(&policy, &caller, &grouped).expect_err("grouped brace match");
    assert_eq!(err.rule_id, "no-infra");
    assert_eq!(err.code, "forbidden_import");
    assert!(
        err.reason.contains("crate::db::x"),
        "diagnostic must name exact forbidden target: {}",
        err.reason
    );

    // Excluded test path is exempt from the forbid_import rule.
    let excluded = boundary_edit(
        "src/domain/tests/order_test.rs",
        None,
        &grouped_imports,
        &[],
    );
    assert!(evaluate_stage_policy(&policy, &caller, &excluded).is_ok());

    let php_imports = vec!["use App\\Infrastructure\\Db;".to_string()];
    let php = boundary_edit("src/domain/order.php", None, &php_imports, &[]);
    let err = evaluate_stage_policy(&policy, &caller, &php).expect_err("backslash match");
    assert!(
        err.reason.contains("App\\Infrastructure\\Db"),
        "diagnostic must name exact backslash target: {}",
        err.reason
    );

    let sym = sample_symbol(
        "sym_sample",
        "ctr_sample",
        &[("infra::connect", EdgeKind::Calls)],
    );
    let ref_edit = boundary_edit("src/domain/order.rs", Some(&sym), &[], &[]);
    let err = evaluate_stage_policy(&policy, &caller, &ref_edit).expect_err("ref match");
    assert!(
        err.reason.contains("infra::connect"),
        "diagnostic must name exact ref target: {}",
        err.reason
    );
}

#[test]
fn allow_only_permits_allowlist_local_scope_and_excludes_while_blocking_others() {
    let policy = RepoPolicy {
        allow_only: vec![AllowOnlyRule {
            id: "domain-purity".into(),
            from: vec!["src/domain/**".into()],
            allow: vec!["std".into(), "crate::shared".into()],
            exclude: vec!["src/domain/tests/**".into()],
            reason: Some("domain stays dependency-pure".into()),
        }],
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();

    let ok_imports = vec![
        "use std::collections::BTreeMap;".to_string(),
        "use crate::shared::{Id, Money};".to_string(),
        "use self::helper;".to_string(),
        "use super::sibling;".to_string(),
        "import { Local } from './local';".to_string(),
        "/* Copyright header */\n// @ts-check".to_string(),
    ];
    let ok_deps = vec!["src/domain/money.rs".to_string()];
    let ok_edit = boundary_edit("src/domain/order.rs", None, &ok_imports, &ok_deps);
    assert!(evaluate_stage_policy(&policy, &caller, &ok_edit).is_ok());

    // Disallowed import inside a grouped brace is rejected with exact target and custom reason.
    let bad_grouped = vec!["use crate::{shared::Id, infra::Pool};".to_string()];
    let err = evaluate_stage_policy(
        &policy,
        &caller,
        &boundary_edit("src/domain/order.rs", None, &bad_grouped, &[]),
    )
    .expect_err("disallowed grouped target");
    assert_eq!(err.rule_id, "domain-purity");
    assert_eq!(err.code, "import_not_allowed");
    assert!(err.reason.contains("crate::infra::Pool"), "{}", err.reason);
    assert!(
        err.reason.contains("domain stays dependency-pure"),
        "{}",
        err.reason
    );

    // Partial prefix match (`stdx` vs `std`) must NOT be permitted by `allow = ["std"]`.
    let partial = vec!["use stdx::extra;".to_string()];
    let err = evaluate_stage_policy(
        &policy,
        &caller,
        &boundary_edit("src/domain/order.rs", None, &partial, &[]),
    )
    .expect_err("stdx must not match allow=[std]");
    assert!(err.reason.contains("stdx::extra"), "{}", err.reason);

    // Relative escape out of `src/domain/**` must be rejected.
    let escape = vec!["import { db } from '../infra/db';".to_string()];
    let err = evaluate_stage_policy(
        &policy,
        &caller,
        &boundary_edit("src/domain/order.ts", None, &escape, &[]),
    )
    .expect_err("relative escape must be rejected");
    assert!(err.reason.contains("../infra/db"), "{}", err.reason);

    // Cross-layer dependency path must be rejected.
    let bad_dep = vec!["src/infra/db.rs".to_string()];
    let err = evaluate_stage_policy(
        &policy,
        &caller,
        &boundary_edit("src/domain/order.rs", None, &[], &bad_dep),
    )
    .expect_err("cross-layer dep must be rejected");
    assert!(err.reason.contains("src/infra/db.rs"), "{}", err.reason);

    // Excluded path and path outside `from` are both permitted.
    assert!(
        evaluate_stage_policy(
            &policy,
            &caller,
            &boundary_edit(
                "src/domain/tests/order_test.rs",
                None,
                &bad_grouped,
                &bad_dep
            ),
        )
        .is_ok()
    );
    assert!(
        evaluate_stage_policy(
            &policy,
            &caller,
            &boundary_edit("src/app/main.rs", None, &bad_grouped, &bad_dep),
        )
        .is_ok()
    );
}

#[test]
fn seal_inbound_to_restricts_callers_and_honors_allow_from_and_exclude() {
    let policy = RepoPolicy {
        seal_inbound_to: vec![SealInboundRule {
            id: "seal-storage".into(),
            target: vec![
                "src/storage".into(),
                "crate::storage".into(),
                "App\\Storage".into(),
            ],
            allow_from: vec!["src/facade/**".into()],
            exclude: vec!["**/tests/**".into()],
            reason: Some("callers must go through facade".into()),
        }],
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();

    let sealed_import = vec!["use crate::{auth::User, storage::Repo};".to_string()];
    let err = evaluate_stage_policy(
        &policy,
        &caller,
        &boundary_edit("src/web/handler.rs", None, &sealed_import, &[]),
    )
    .expect_err("unauthorized caller");
    assert_eq!(err.rule_id, "seal-storage");
    assert_eq!(err.code, "sealed_inbound_import");
    assert!(
        err.reason.contains("crate::storage::Repo"),
        "{}",
        err.reason
    );
    assert!(
        err.reason.contains("callers must go through facade"),
        "{}",
        err.reason
    );

    // Relative import resolving into `src/storage` is also blocked.
    let relative_sealed = vec!["import { open } from '../storage/db';".to_string()];
    let err = evaluate_stage_policy(
        &policy,
        &caller,
        &boundary_edit("src/web/handler.ts", None, &relative_sealed, &[]),
    )
    .expect_err("relative import into sealed target");
    assert!(err.reason.contains("../storage/db"), "{}", err.reason);

    // Backslash namespace is blocked from unauthorized callers.
    let php_sealed = vec!["use App\\Storage\\Engine;".to_string()];
    let err = evaluate_stage_policy(
        &policy,
        &caller,
        &boundary_edit("src/web/handler.php", None, &php_sealed, &[]),
    )
    .expect_err("backslash sealed import");
    assert!(
        err.reason.contains("App\\Storage\\Engine"),
        "{}",
        err.reason
    );

    // Segment boundary: `crate::storage_mock` is NOT blocked by `crate::storage`.
    let sibling_prefix = vec!["use crate::storage_mock::Fake;".to_string()];
    assert!(
        evaluate_stage_policy(
            &policy,
            &caller,
            &boundary_edit("src/web/handler.rs", None, &sibling_prefix, &[]),
        )
        .is_ok()
    );

    // Authorized caller (`allow_from`) and excluded path (`exclude`) are both allowed.
    assert!(
        evaluate_stage_policy(
            &policy,
            &caller,
            &boundary_edit("src/facade/api.rs", None, &sealed_import, &[]),
        )
        .is_ok()
    );
    assert!(
        evaluate_stage_policy(
            &policy,
            &caller,
            &boundary_edit("src/web/tests/handler_test.rs", None, &sealed_import, &[]),
        )
        .is_ok()
    );
}

#[test]
fn snapshot_merge_and_resolved_same_layer_refs_respect_allow_only_and_seal_inbound() {
    let domain_a = Container::new("c_dom_a", "text", "module", "src/domain/order.rs", false);
    let domain_b = Container::new("c_dom_b", "text", "module", "src/domain/money.rs", false);
    let storage = Container::new("c_stor", "text", "module", "src/storage/db.rs", false);

    let sym_money = sample_symbol("rs::src/domain/money.rs::Money", "c_dom_b", &[]);
    let sym_db = sample_symbol("rs::src/storage/db.rs::open", "c_stor", &[]);
    let sym_order_before = sample_symbol("rs::src/domain/order.rs::place", "c_dom_a", &[]);

    let mut containers = BTreeMap::new();
    containers.insert(domain_a.container_id.clone(), domain_a);
    containers.insert(domain_b.container_id.clone(), domain_b);
    containers.insert(storage.container_id.clone(), storage);

    let mut before_syms = BTreeMap::new();
    before_syms.insert(sym_money.symbol_id.clone(), sym_money.clone());
    before_syms.insert(sym_db.symbol_id.clone(), sym_db.clone());
    before_syms.insert(sym_order_before.symbol_id.clone(), sym_order_before);
    let before = Snapshot::from_maps(before_syms.clone(), containers.clone());

    let policy = RepoPolicy {
        allow_only: vec![AllowOnlyRule {
            id: "domain-purity".into(),
            from: vec!["src/domain/**".into()],
            allow: vec!["std".into()],
            exclude: Vec::new(),
            reason: None,
        }],
        seal_inbound_to: vec![SealInboundRule {
            id: "seal-storage".into(),
            target: vec!["src/storage".into()],
            allow_from: vec!["src/facade/**".into()],
            exclude: Vec::new(),
            reason: None,
        }],
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();
    let ctx = PolicyContext::caller(&policy, &caller);

    // Same-layer resolved symbol call (opaque symbol ID) must NOT trigger a false positive.
    let mut same_layer_syms = before_syms.clone();
    same_layer_syms.insert(
        "rs::src/domain/order.rs::place".into(),
        sample_symbol(
            "rs::src/domain/order.rs::place",
            "c_dom_a",
            &[("rs::src/domain/money.rs::Money", EdgeKind::Calls)],
        ),
    );
    let same_layer_after = Snapshot::from_maps(same_layer_syms, containers.clone());
    assert!(ctx.check_change(&before, &same_layer_after).is_ok());

    // Cross-layer resolved call into `src/storage/db.rs` is caught during merge check.
    let mut cross_layer_syms = before_syms;
    cross_layer_syms.insert(
        "rs::src/domain/order.rs::place".into(),
        sample_symbol(
            "rs::src/domain/order.rs::place",
            "c_dom_a",
            &[("rs::src/storage/db.rs::open", EdgeKind::Calls)],
        ),
    );
    let cross_layer_after = Snapshot::from_maps(cross_layer_syms, containers);
    let err = ctx
        .check_change(&before, &cross_layer_after)
        .expect_err("cross-layer resolved dep must be denied");
    assert!(err.reason.contains("src/storage/db.rs"), "{}", err.reason);
}

#[test]
fn redteam_boundary_parser_bypasses_are_closed() {
    // 1. Whitespace and inline comments around separators normalize cleanly.
    assert_eq!(
        split_segments("rusqlite :: Connection"),
        vec!["rusqlite", "Connection"]
    );
    assert_eq!(split_segments("foo . bar"), vec!["foo", "bar"]);
    assert_eq!(
        extract_import_targets("from foo . bar import baz"),
        vec!["foo.bar.baz"]
    );
    assert_eq!(
        split_segments(&extract_import_targets("import foo . bar;")[0]),
        vec!["foo", "bar"]
    );
    assert_eq!(
        split_segments(&extract_import_targets("use rusqlite :: Connection;")[0]),
        vec!["rusqlite", "Connection"]
    );
    assert_eq!(
        split_segments(&extract_import_targets("use rusqlite/* */::Connection;")[0]),
        vec!["rusqlite", "Connection"]
    );
    assert!(target_matches_pattern(
        "src/domain/order.rs",
        "rusqlite :: Connection",
        "rusqlite/**"
    ));

    // 2. Nested block comments and mixed quoted/unquoted statements never hide unquoted imports.
    assert_eq!(
        extract_import_targets("/* /* */ \"std\" */ use rusqlite::Connection;"),
        vec!["rusqlite::Connection"]
    );
    assert_eq!(
        extract_import_targets("/* /* */ import \"rusqlite\";"),
        vec!["rusqlite"]
    );
    let mixed = extract_import_targets("\"std\" use rusqlite::Connection;");
    assert!(
        mixed.iter().any(|t| t == "rusqlite::Connection"),
        "unquoted import after string literal must not be dropped: {mixed:?}"
    );

    // 3. Deep brace nesting (>32 levels) and unbalanced braces fail closed without raw `{` tokens.
    let deep_nested = format!(
        "use {}rusqlite::Connection{};",
        "{".repeat(40),
        "}".repeat(40)
    );
    assert_eq!(
        extract_import_targets(&deep_nested),
        vec!["rusqlite::Connection"]
    );
    let deep_grouped = format!(
        "use crate::{}db::x, auth::y{};",
        "{".repeat(40),
        "}".repeat(40)
    );
    assert_eq!(
        extract_import_targets(&deep_grouped),
        vec!["crate::db::x", "crate::auth::y"]
    );
    assert_eq!(
        extract_import_targets("use {rusqlite::Connection"),
        vec!["rusqlite::Connection"]
    );

    // End-to-end policy enforcement: all bypass attempts are rejected by forbid_imports and allow_only.
    let policy = RepoPolicy {
        forbid_imports: vec![ForbidImportRule {
            id: "no-rusqlite".into(),
            from: vec!["src/domain/**".into()],
            exclude: Vec::new(),
            to: vec!["rusqlite".into(), "foo.bar".into()],
        }],
        allow_only: vec![AllowOnlyRule {
            id: "domain-std-only".into(),
            from: vec!["src/domain/**".into()],
            allow: vec!["std".into()],
            exclude: Vec::new(),
            reason: None,
        }],
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();

    for bypass in [
        "use rusqlite :: Connection;".to_string(),
        "use rusqlite/* */::Connection;".to_string(),
        "from foo . bar import baz".to_string(),
        "import foo . bar;".to_string(),
        "/* /* */ \"std\" */ use rusqlite::Connection;".to_string(),
        "\"std\" use rusqlite::Connection;".to_string(),
        deep_nested,
    ] {
        let imports = vec![bypass.clone()];
        let err = evaluate_stage_policy(
            &policy,
            &caller,
            &boundary_edit("src/domain/order.rs", None, &imports, &[]),
        )
        .expect_err(&format!("bypass must be rejected: {bypass}"));
        assert_eq!(
            err.code, "forbidden_import",
            "bypass={bypass:?} err={err:?}"
        );
    }
}

#[test]
fn redteam_dotted_glob_whitespace_bypass_is_closed() {
    let policy = RepoPolicy {
        forbid_imports: vec![ForbidImportRule {
            id: "no-foo-star".into(),
            from: vec!["src/**".into()],
            to: vec!["foo.*".into()],
            exclude: Vec::new(),
        }],
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();
    let imports = vec!["import foo . bar;".to_string()];
    let err = evaluate_stage_policy(
        &policy,
        &caller,
        &boundary_edit("src/app.py", None, &imports, &[]),
    )
    .expect_err("whitespace around `.` must not bypass dotted glob `foo.*`");
    assert_eq!(err.code, "forbidden_import");
}
