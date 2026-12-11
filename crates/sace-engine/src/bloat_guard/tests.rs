use super::*;
use sace_model::EdgeKind;
use sace_model::{Container, Contract, DependencyEdge};

pub(super) fn make_container(id: &str, path: &str, members: &[&str]) -> Container {
    let mut c = Container::new(id, "generic", "module", path, false);
    c.members = members.iter().map(|s| (*s).to_owned()).collect();
    c.rehash();
    c
}

pub(super) fn make_symbol(
    id: &str,
    container_id: &str,
    kind: &str,
    display_name: &str,
    visibility: &str,
    body: &str,
    refs: &[(&str, EdgeKind)],
) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "generic".into(),
        kind: kind.into(),
        display_name: display_name.into(),
        namespace: "value".into(),
        container_id: container_id.into(),
        parent_id: None,
        visibility: visibility.into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("generic", display_name),
        refs: refs
            .iter()
            .map(|(to, kind)| DependencyEdge {
                to: (*to).into(),
                kind: kind.clone(),
            })
            .collect(),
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

pub(super) fn snapshot_from(containers: Vec<Container>, symbols: Vec<SymbolVersion>) -> Snapshot {
    let cmap = containers
        .into_iter()
        .map(|c| (c.container_id.clone(), c))
        .collect();
    let smap = symbols
        .into_iter()
        .map(|s| (s.symbol_id.clone(), s))
        .collect();
    Snapshot::from_maps(smap, cmap)
}

#[test]
fn duplicate_helper_detects_normalized_match_across_containers() {
    let existing = make_symbol(
        "sym_scratch_struct",
        "ctr_host",
        "fn",
        "sace_host::ScratchDir",
        "public",
        "fn ScratchDir() { return resolve_temp_path(config, prefix); }",
        &[],
    );
    let before = snapshot_from(
        vec![make_container(
            "ctr_host",
            "crates/sace-host/src/scratch",
            &["sym_scratch_struct"],
        )],
        vec![existing.clone()],
    );

    let new_exact = make_symbol(
        "sym_scratch_fn",
        "ctr_util",
        "fn",
        "scratch_dir",
        "private",
        "fn scratch_dir() { return resolve_temp_path(config, prefix); }",
        &[],
    );
    let new_prefixed = make_symbol(
        "sym_make_scratch_fn",
        "ctr_other",
        "fn",
        "make_scratch_dir",
        "private",
        "fn make_scratch_dir() { return resolve_temp_path(config, prefix); }",
        &[],
    );
    let after = snapshot_from(
        vec![
            make_container(
                "ctr_host",
                "crates/sace-host/src/scratch",
                &["sym_scratch_struct"],
            ),
            make_container("ctr_util", "crates/app/src/util", &["sym_scratch_fn"]),
            make_container(
                "ctr_other",
                "crates/app/src/other",
                &["sym_make_scratch_fn"],
            ),
        ],
        vec![existing, new_exact, new_prefixed],
    );

    let options = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Warn,
        duplicate_helpers: true,
        ..BloatPolicyOptions::default()
    };
    let report = analyze_snapshots(&before, &after, None, &options);
    assert!(!report.blocked);
    assert_eq!(report.counts.duplicate_helpers, 2);
    assert!(report.signals.iter().all(|s| {
        s.kind == BloatSignalKind::DuplicateHelper
            && s.severity == BloatSeverity::Warn
            && s.related_symbol_ids.contains(&"sym_scratch_struct".into())
            && s.summary.contains("sace_host::ScratchDir")
    }));
}

#[test]
fn same_name_with_unrelated_body_and_contract_is_not_a_duplicate() {
    let existing = make_symbol(
        "sym_parse_a",
        "ctr_a",
        "fn",
        "parse_header_line",
        "private",
        "fn parse_header_line(input: &str) -> Option<Header> { split_http_colon(input) }",
        &[],
    );
    let before = snapshot_from(
        vec![make_container(
            "ctr_a",
            "crates/a/src/lib",
            &["sym_parse_a"],
        )],
        vec![existing.clone()],
    );
    let unrelated = make_symbol(
        "sym_parse_b",
        "ctr_b",
        "fn",
        "parse_header_line",
        "private",
        "fn parse_header_line(bytes: &[u8]) -> u32 { checksum_crc32_le(bytes) }",
        &[],
    );
    let after = snapshot_from(
        vec![
            make_container("ctr_a", "crates/a/src/lib", &["sym_parse_a"]),
            make_container("ctr_b", "crates/b/src/lib", &["sym_parse_b"]),
        ],
        vec![existing, unrelated],
    );
    let options = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        duplicate_helpers: true,
        ..BloatPolicyOptions::default()
    };
    let report = analyze_snapshots(&before, &after, None, &options);
    assert!(!report.blocked);
    assert_eq!(report.counts.duplicate_helpers, 0);

    let existing_impl = make_symbol(
        "sym_sql_impl",
        "ctr_sql",
        "impl",
        "impl_LanguageAdapter_for_SqlAdapter",
        "private",
        "impl LanguageAdapter for SqlAdapter {}",
        &[("sym_trait_adapter", EdgeKind::Implements)],
    );

    let mut existing_method = make_symbol(
        "sym_sql_lang",
        "ctr_sql",
        "method",
        "language_for_path",
        "private",
        "fn language_for_path(&self, path: &str) -> Option<&str> { path.ends_with(\".sql\").then_some(\"sql\") }",
        &[],
    );
    existing_method.parent_id = Some("sym_sql_impl".to_owned());

    let new_impl = make_symbol(
        "sym_prisma_impl",
        "ctr_prisma",
        "impl",
        "impl_LanguageAdapter_for_PrismaAdapter",
        "private",
        "impl LanguageAdapter for PrismaAdapter {}",
        &[("sym_prisma_impl", EdgeKind::TraitImpl)],
    );

    let mut new_method = make_symbol(
        "sym_prisma_lang",
        "ctr_prisma",
        "method",
        "language_for_path",
        "private",
        "fn language_for_path(&self, path: &str) -> Option<&str> { path.ends_with(\".prisma\").then_some(\"prisma\") }",
        &[],
    );
    new_method.parent_id = Some("sym_prisma_impl".to_owned());

    let trait_before = snapshot_from(
        vec![make_container(
            "ctr_sql",
            "crates/sace-adapter-sql/src/lib.rs",
            &["sym_sql_impl", "sym_sql_lang"],
        )],
        vec![existing_impl.clone(), existing_method.clone()],
    );
    let trait_after = snapshot_from(
        vec![
            make_container(
                "ctr_sql",
                "crates/sace-adapter-sql/src/lib.rs",
                &["sym_sql_impl", "sym_sql_lang"],
            ),
            make_container(
                "ctr_prisma",
                "crates/sace-adapter-prisma/src/lib.rs",
                &["sym_prisma_impl", "sym_prisma_lang"],
            ),
        ],
        vec![existing_impl, existing_method, new_impl, new_method],
    );
    let trait_report = analyze_snapshots(&trait_before, &trait_after, None, &options);
    assert!(!trait_report.blocked);
    assert_eq!(trait_report.counts.duplicate_helpers, 0);
}

#[test]
fn report_includes_total_before_signal_cap() {
    let symbols = (0..MAX_BLOAT_SIGNALS + 5)
        .map(|index| {
            make_symbol(
                &format!("symbol-{index}"),
                "app",
                "function",
                "helper",
                "private",
                "first line\nsecond line",
                &[],
            )
        })
        .collect();
    let after = snapshot_from(vec![], symbols);
    let options = BloatPolicyOptions {
        max_symbol_lines: Some(1),
        ..BloatPolicyOptions::default()
    };
    let report = analyze_snapshots(&Snapshot::default(), &after, None, &options);
    assert_eq!(report.signals.len(), MAX_BLOAT_SIGNALS);
    assert_eq!(report.total_signals, MAX_BLOAT_SIGNALS + 5);
    assert_eq!(report.counts.total, report.total_signals);
    assert!(report.truncated);
}

#[test]
fn orphan_detection_flags_newly_orphaned_and_ignores_preexisting_or_deleted() {
    let caller = make_symbol(
        "sym_entry",
        "ctr_app",
        "fn",
        "main",
        "public",
        "fn main() { helper_a(); }",
        &[("sym_helper_a", EdgeKind::Calls)],
    );
    let helper_a = make_symbol(
        "sym_helper_a",
        "ctr_app",
        "fn",
        "helper_a",
        "private",
        "fn helper_a() {}",
        &[],
    );
    let legacy_dead = make_symbol(
        "sym_legacy_dead",
        "ctr_app",
        "fn",
        "legacy_dead",
        "private",
        "fn legacy_dead() {}",
        &[],
    );
    let before = snapshot_from(
        vec![make_container(
            "ctr_app",
            "src/app",
            &["sym_entry", "sym_helper_a", "sym_legacy_dead"],
        )],
        vec![caller, helper_a.clone(), legacy_dead.clone()],
    );

    // Refactor removes the call to helper_a (newly orphaned!), adds unreferenced new_dead,
    // adds exported_api (public, not flagged unless include_exported_orphans), and leaves
    // legacy_dead untouched (must NOT false-positive).
    let updated_caller = make_symbol(
        "sym_entry",
        "ctr_app",
        "fn",
        "main",
        "public",
        "fn main() {}",
        &[],
    );
    let new_dead = make_symbol(
        "sym_new_dead",
        "ctr_app",
        "fn",
        "unused_helper",
        "private",
        "fn unused_helper() {}",
        &[],
    );
    let exported_api = make_symbol(
        "sym_exported",
        "ctr_app",
        "fn",
        "public_api",
        "public",
        "pub fn public_api() {}",
        &[],
    );
    let after = snapshot_from(
        vec![make_container(
            "ctr_app",
            "src/app",
            &[
                "sym_entry",
                "sym_helper_a",
                "sym_legacy_dead",
                "sym_new_dead",
                "sym_exported",
            ],
        )],
        vec![
            updated_caller,
            helper_a,
            legacy_dead,
            new_dead,
            exported_api,
        ],
    );

    let options = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Warn,
        orphan_symbols: true,
        ..BloatPolicyOptions::default()
    };
    let report = analyze_snapshots(&before, &after, None, &options);
    let flagged: BTreeSet<&str> = report
        .signals
        .iter()
        .flat_map(|s| s.symbol_ids.iter().map(String::as_str))
        .collect();
    assert_eq!(flagged, BTreeSet::from(["sym_helper_a", "sym_new_dead"]));

    // Deleting helper_a & legacy_dead in a cleanup commit produces zero orphan signals.
    let cleaned = snapshot_from(
        vec![make_container("ctr_app", "src/app", &["sym_entry"])],
        vec![make_symbol(
            "sym_entry",
            "ctr_app",
            "fn",
            "main",
            "public",
            "fn main() {}",
            &[],
        )],
    );
    let cleanup_report = analyze_snapshots(&before, &cleaned, None, &options);
    assert!(cleanup_report.signals.is_empty(), "{cleanup_report:?}");
}

#[test]
fn growth_guardrails_ratchet_allows_shrinking_and_flags_growing() {
    let big_body = (0..12)
        .map(|i| format!("let x{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let bigger_body = (0..15)
        .map(|i| format!("let x{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let smaller_body = (0..10)
        .map(|i| format!("let x{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");

    let before = snapshot_from(
        vec![make_container("ctr_big", "src/monolith", &["sym_big"])],
        vec![make_symbol(
            "sym_big",
            "ctr_big",
            "fn",
            "process_all",
            "public",
            &big_body,
            &[],
        )],
    );
    let grown = snapshot_from(
        vec![make_container("ctr_big", "src/monolith", &["sym_big"])],
        vec![make_symbol(
            "sym_big",
            "ctr_big",
            "fn",
            "process_all",
            "public",
            &bigger_body,
            &[],
        )],
    );
    let shrunk = snapshot_from(
        vec![make_container("ctr_big", "src/monolith", &["sym_big"])],
        vec![make_symbol(
            "sym_big",
            "ctr_big",
            "fn",
            "process_all",
            "public",
            &smaller_body,
            &[],
        )],
    );

    let options = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        max_container_lines: Some(8),
        max_symbol_lines: Some(8),
        ..BloatPolicyOptions::default()
    };

    let grown_report = analyze_snapshots(&before, &grown, None, &options);
    assert!(grown_report.blocked);
    assert_eq!(grown_report.counts.container_growth, 1);
    assert_eq!(grown_report.counts.symbol_growth, 1);
    assert!(
        grown_report
            .signals
            .iter()
            .all(|s| s.severity == BloatSeverity::Error)
    );

    // Even though shrunk is still 10 > 8 lines, shrinking strictly below 12 lines passes!
    let shrunk_report = analyze_snapshots(&before, &shrunk, None, &options);
    assert!(!shrunk_report.blocked);
    assert!(shrunk_report.signals.is_empty(), "{shrunk_report:?}");
}

#[test]
fn growth_warning_thresholds_remain_advisory_in_error_mode() {
    let snapshot = |lines| {
        snapshot_from(
            vec![make_container("ctr", "src/module", &["sym"])],
            vec![make_symbol(
                "sym",
                "ctr",
                "fn",
                "process",
                "public",
                &"statement\n".repeat(lines),
                &[],
            )],
        )
    };
    let policy = RepoPolicy {
        enforcement: Some(PolicyEnforcement::Error),
        duplicate_helpers: Some(false),
        orphan_symbols: Some(false),
        warn_container_lines: Some(3),
        warn_symbol_lines: Some(3),
        ..RepoPolicy::default()
    };
    let before = snapshot(3);
    let warning_only = BloatPolicyOptions::from_repo_policy(&policy);
    assert!(warning_only.any_enabled());
    let report = analyze_snapshots(&before, &snapshot(6), None, &warning_only);
    assert!(!report.blocked);
    assert_eq!(report.counts.container_growth, 1);
    assert_eq!(report.counts.symbol_growth, 1);
    assert!(
        report
            .signals
            .iter()
            .all(|s| s.severity == BloatSeverity::Warn)
    );

    let dual = BloatPolicyOptions {
        max_container_lines: Some(10),
        max_symbol_lines: Some(6),
        ..warning_only
    };
    assert!(
        analyze_snapshots(&snapshot(2), &before, None, &dual)
            .signals
            .is_empty()
    );
    let at_cap = analyze_snapshots(&before, &snapshot(6), None, &dual);
    assert!(!at_cap.blocked);
    assert_eq!(at_cap.signals.len(), 2);
    assert!(
        at_cap
            .signals
            .iter()
            .all(|s| s.severity == BloatSeverity::Warn)
    );

    let mixed = analyze_snapshots(&before, &snapshot(7), None, &dual);
    assert!(mixed.blocked);
    assert_eq!(mixed.signals.len(), 2);
    assert_eq!(mixed.signals[0].severity, BloatSeverity::Warn);
    assert_eq!(mixed.signals[1].severity, BloatSeverity::Error);
}

#[test]
fn is_test_path_matches_extension_agnostic_test_paths() {
    for test_path in [
        "src/foo_test.ts",
        "pkg/test_bar.py",
        "app/baz_spec.rb",
        "crates/app/src/qux_test.rs",
        "pkg/handler_test.go",
        "ui/button.test.tsx",
        "ui/button.spec.js",
        "src/tests/helpers.rs",
        "src/test/Util.java",
        "web/__tests__/store.ts",
        "ruby/spec/model.rb",
        "ruby/specs/model.rb",
        "pkg\\windows_test.go",
        "src/foo_test",
    ] {
        assert!(
            is_test_path(test_path),
            "expected `{test_path}` to be classified as a test path"
        );
    }

    for non_test_path in [
        "src/foo.rs",
        "src/contest.rs",
        "src/latest.go",
        "src/testing_helpers.py",
        "src/inspector.ts",
        "src/spec_builder.rb",
        "src/protest_handler.ts",
        "",
    ] {
        assert!(
            !is_test_path(non_test_path),
            "expected `{non_test_path}` NOT to be classified as a test path"
        );
    }
}

#[test]
fn growth_guardrails_scales_linearly_across_many_containers_and_symbols() {
    let container_count = 500usize;
    let symbols_per_container = 4usize;
    let small_body = "let a = 1;\nlet b = 2;";
    let oversized_before_body =
        "let x = 1;\nlet x = 2;\nlet x = 3;\nlet x = 4;\nlet x = 5;\nlet x = 6;";
    let shrunk_after_body = "let x = 1;\nlet x = 2;\nlet x = 3;\nlet x = 4;\nlet x = 5;";
    let grown_after_body =
        "let x = 1;\nlet x = 2;\nlet x = 3;\nlet x = 4;\nlet x = 5;\nlet x = 6;\nlet x = 7;";

    let mut before_containers = Vec::with_capacity(container_count);
    let mut after_containers = Vec::with_capacity(container_count);
    let mut before_symbols = Vec::with_capacity(container_count * symbols_per_container);
    let mut after_symbols = Vec::with_capacity(container_count * symbols_per_container);

    for c_idx in 0..container_count {
        let cid = format!("ctr_{c_idx:04}");
        let path = format!("src/mod_{c_idx:04}");
        let mut member_ids = Vec::with_capacity(symbols_per_container);

        for s_idx in 0..symbols_per_container {
            let sid = format!("sym_{c_idx:04}_{s_idx}");
            let (before_body, after_body) = match c_idx {
                0 => (oversized_before_body, shrunk_after_body),
                1 => (oversized_before_body, grown_after_body),
                _ => (small_body, small_body),
            };
            before_symbols.push(make_symbol(
                &sid,
                &cid,
                "fn",
                &format!("fn_{c_idx}_{s_idx}"),
                "private",
                before_body,
                &[],
            ));
            after_symbols.push(make_symbol(
                &sid,
                &cid,
                "fn",
                &format!("fn_{c_idx}_{s_idx}"),
                "private",
                after_body,
                &[],
            ));
            member_ids.push(sid);
        }

        let member_refs: Vec<&str> = member_ids.iter().map(String::as_str).collect();
        let mut before_c = make_container(&cid, &path, &member_refs);
        let mut after_c = make_container(&cid, &path, &member_refs);
        if c_idx == 1 {
            before_c.external_imports = vec!["dep_a".into(), "dep_b".into()];
            before_c.rehash();
            after_c.external_imports = vec!["dep_a".into(), "dep_b".into()];
            after_c.rehash();
        }
        before_containers.push(before_c);
        after_containers.push(after_c);
    }

    let before = snapshot_from(before_containers, before_symbols);
    let after = snapshot_from(after_containers, after_symbols);

    assert_eq!(container_line_count(&before, "ctr_0001"), 26);
    assert_eq!(container_line_count(&after, "ctr_0001"), 30);

    let options = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        max_container_lines: Some(16),
        ..BloatPolicyOptions::default()
    };

    let report = analyze_snapshots(&before, &after, None, &options);
    assert!(report.blocked);
    assert_eq!(report.counts.container_growth, 1);
    assert_eq!(report.signals.len(), 1);
    let signal = &report.signals[0];
    assert_eq!(signal.kind, BloatSignalKind::ContainerGrowth);
    assert_eq!(signal.container_paths, vec!["src/mod_0001".to_owned()]);
    assert!(
        signal.summary.contains("from 26 to 30 lines"),
        "{}",
        signal.summary
    );
}

#[test]
fn inherent_impl_with_for_text_is_not_exempt_while_trait_impl_metadata_is() {
    let existing = make_symbol(
        "sym_existing_dup",
        "ctr_a",
        "function",
        "compute_checksum_digest",
        "private",
        "fn compute_checksum_digest(buf: &[u8]) -> u64 { fold_crc_bytes(buf, seed_state) }",
        &[],
    );
    let before = snapshot_from(
        vec![make_container(
            "ctr_a",
            "crates/a/src/lib",
            &["sym_existing_dup"],
        )],
        vec![existing.clone()],
    );

    // 1. Inherent impl whose doc comment contains " for " must NOT be exempted.
    let doc_inherent_impl = make_symbol(
        "sym_doc_impl",
        "ctr_b",
        "impl",
        "impl_Foo",
        "private",
        "/// Helper for Foo\nimpl Foo {}",
        &[],
    );
    let mut doc_method = make_symbol(
        "sym_doc_dup",
        "ctr_b",
        "function",
        "compute_checksum_digest",
        "private",
        "fn compute_checksum_digest(buf: &[u8]) -> u64 { fold_crc_bytes(buf, seed_state) }",
        &[],
    );
    doc_method.parent_id = Some("sym_doc_impl".to_owned());

    // 2. Inherent impl with HRTB `for<'a>` bound must NOT be exempted.
    let hrtb_inherent_impl = make_symbol(
        "sym_hrtb_impl",
        "ctr_c",
        "impl",
        "impl_Foo",
        "private",
        "impl<F> Foo<F> where F: for<'a> Fn(&'a str) {}",
        &[],
    );
    let mut hrtb_method = make_symbol(
        "sym_hrtb_dup",
        "ctr_c",
        "function",
        "compute_checksum_digest",
        "private",
        "fn compute_checksum_digest(buf: &[u8]) -> u64 { fold_crc_bytes(buf, seed_state) }",
        &[],
    );
    hrtb_method.parent_id = Some("sym_hrtb_impl".to_owned());

    // 3. Multi-line trait impl tagged via `EdgeKind::TraitImpl` IS exempted.
    let trait_impl_edge = make_symbol(
        "sym_trait_edge_impl",
        "ctr_d",
        "impl",
        "impl_MyTrait_for_Foo",
        "private",
        "impl MyTrait\nfor Foo {}",
        &[("sym_trait_edge_impl", EdgeKind::TraitImpl)],
    );
    let mut trait_edge_method = make_symbol(
        "sym_trait_edge_dup",
        "ctr_d",
        "function",
        "compute_checksum_digest",
        "private",
        "fn compute_checksum_digest(buf: &[u8]) -> u64 { fold_crc_bytes(buf, seed_state) }",
        &[],
    );
    trait_edge_method.parent_id = Some("sym_trait_edge_impl".to_owned());

    // 4. Trait impl tagged via `kind == "trait_impl"` IS exempted.
    let trait_impl_kind = make_symbol(
        "sym_trait_kind_impl",
        "ctr_e",
        "trait_impl",
        "impl_OtherTrait_for_Bar",
        "private",
        "impl OtherTrait\nfor Bar {}",
        &[],
    );
    let mut trait_kind_method = make_symbol(
        "sym_trait_kind_dup",
        "ctr_e",
        "function",
        "compute_checksum_digest",
        "private",
        "fn compute_checksum_digest(buf: &[u8]) -> u64 { fold_crc_bytes(buf, seed_state) }",
        &[],
    );
    trait_kind_method.parent_id = Some("sym_trait_kind_impl".to_owned());

    let after = snapshot_from(
        vec![
            make_container("ctr_a", "crates/a/src/lib", &["sym_existing_dup"]),
            make_container(
                "ctr_b",
                "crates/b/src/lib",
                &["sym_doc_impl", "sym_doc_dup"],
            ),
            make_container(
                "ctr_c",
                "crates/c/src/lib",
                &["sym_hrtb_impl", "sym_hrtb_dup"],
            ),
            make_container(
                "ctr_d",
                "crates/d/src/lib",
                &["sym_trait_edge_impl", "sym_trait_edge_dup"],
            ),
            make_container(
                "ctr_e",
                "crates/e/src/lib",
                &["sym_trait_kind_impl", "sym_trait_kind_dup"],
            ),
        ],
        vec![
            existing,
            doc_inherent_impl,
            doc_method,
            hrtb_inherent_impl,
            hrtb_method,
            trait_impl_edge,
            trait_edge_method,
            trait_impl_kind,
            trait_kind_method,
        ],
    );

    let options = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        duplicate_helpers: true,
        ..BloatPolicyOptions::default()
    };
    let report = analyze_snapshots(&before, &after, None, &options);
    assert!(report.blocked);
    let flagged: BTreeSet<&str> = report
        .signals
        .iter()
        .flat_map(|s| s.symbol_ids.iter().map(String::as_str))
        .collect();
    assert_eq!(flagged, BTreeSet::from(["sym_doc_dup", "sym_hrtb_dup"]));
}

#[test]
fn check_tx_bloat_policy_suppresses_unresolved_member_call_before_truncation() {
    let caller = make_symbol(
        "sym_caller",
        "ctr_hub",
        "function",
        "checkHub",
        "public",
        "function checkHub(s) { return s.isOpen(); }",
        &[("isOpen/0", EdgeKind::UnresolvedMemberCall)],
    );
    let base_snap = snapshot_from(
        vec![
            make_container("ctr_hub", "src/hub.ts", &["sym_caller"]),
            make_container("ctr_session", "src/session.ts", &[]),
        ],
        vec![caller],
    );
    let (store, root_commit) = crate::MemoryStore::init_with_root(base_snap.clone(), "main");
    let head_snap = store.get_commit(&root_commit).unwrap().snapshot_id;

    let mut method = make_symbol(
        "sym_is_open",
        "ctr_session",
        "method",
        "MeshSession.isOpen",
        "private",
        "private isOpen(): boolean { return true; }",
        &[],
    );
    method.contract = Contract::new("typescript", "method isOpen: () => boolean");
    method.rehash();

    let mut ctr_session = make_container("ctr_session", "src/session.ts", &["sym_is_open"]);
    ctr_session.rehash();
    let tx = TxHandle {
        tx_id: 1,
        agent_id: "test".into(),
        target_ref: "main".into(),
        base_commit: root_commit,
        base_snapshot_id: head_snap.clone(),
        writes: BTreeMap::from([(method.symbol_id.clone(), method.clone())]),
        order_touched: BTreeSet::new(),
        contract_overrides: BTreeMap::new(),
        container_writes: BTreeMap::from([(ctr_session.container_id.clone(), ctr_session)]),
        deleted_containers: BTreeSet::new(),
        container_bases: BTreeMap::new(),
        staged_source_writes: BTreeMap::new(),
        unresolved_ratchet: crate::UnresolvedRatchet::default(),
    };
    let policy = RepoPolicy {
        enforcement: Some(PolicyEnforcement::Error),
        orphan_symbols: Some(true),
        duplicate_helpers: Some(false),
        ..Default::default()
    };
    check_tx_bloat_policy(&store, &tx, &head_snap, &BTreeMap::new(), &policy, None).expect(
        "method called via UnresolvedMemberCall must not be blocked by check_tx_bloat_policy",
    );

    let mut after = base_snap.clone();
    after.symbols.insert(method.symbol_id.clone(), method);
    let mut extra_ids = Vec::new();
    for i in 0..70 {
        let id = format!("sym_dead_{i:02}");
        let dead = make_symbol(
            &id,
            "ctr_session",
            "function",
            &format!("dead_{i:02}"),
            "private",
            "fn dead() {}",
            &[],
        );
        after.symbols.insert(id.clone(), dead);
        extra_ids.push(id);
    }
    if let Some(c) = after.containers.get_mut("ctr_session") {
        c.members.push("sym_is_open".into());
        c.members.extend(extra_ids);
    }
    let opts = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        orphan_symbols: true,
        ..Default::default()
    };
    let report = analyze_snapshots_with_store(Some(&store), &base_snap, &after, None, &opts);
    assert_eq!(report.counts.orphan_symbols, 70);
    assert_eq!(report.total_signals, 70);
    assert!(report.truncated);
    assert!(
        !report
            .signals
            .iter()
            .any(|s| s.symbol_ids.iter().any(|id| id == "sym_is_open"))
    );
}

#[test]
fn micro_spillover_flags_tiny_new_file_only_next_to_near_cap_sibling() {
    let body = |n: usize| {
        (0..n)
            .map(|i| format!("let v{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let mut before = Snapshot::default();
    before.containers.insert(
        "ctr_big".into(),
        make_container("ctr_big", "src/gen/heap_ast.rs", &["sym_big"]),
    );
    before.symbols.insert(
        "sym_big".into(),
        make_symbol(
            "sym_big",
            "ctr_big",
            "function",
            "big",
            "public",
            &body(90),
            &[],
        ),
    );
    before.containers.insert(
        "ctr_small_dir".into(),
        make_container("ctr_small_dir", "src/other/normal.rs", &["sym_small_dir"]),
    );
    before.symbols.insert(
        "sym_small_dir".into(),
        make_symbol(
            "sym_small_dir",
            "ctr_small_dir",
            "function",
            "normal",
            "public",
            &body(30),
            &[],
        ),
    );
    before.containers.insert(
        "ctr_existing_tiny".into(),
        make_container(
            "ctr_existing_tiny",
            "src/gen/legacy_tiny.rs",
            &["sym_legacy"],
        ),
    );
    before.symbols.insert(
        "sym_legacy".into(),
        make_symbol(
            "sym_legacy",
            "ctr_existing_tiny",
            "function",
            "legacy",
            "public",
            &body(5),
            &[],
        ),
    );

    let options = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        max_container_lines: Some(100),
        min_spillover_lines: Some(20),
        ..BloatPolicyOptions::default()
    };

    // Case 1: Tiny new spillover file next to 90-line sibling (cap 100, near_cap 85) -> blocked.
    let mut spillover = before.clone();
    spillover.containers.insert(
        "ctr_spill".into(),
        make_container("ctr_spill", "src/gen/heap_decimal.rs", &["sym_spill"]),
    );
    spillover.symbols.insert(
        "sym_spill".into(),
        make_symbol(
            "sym_spill",
            "ctr_spill",
            "function",
            "dec",
            "public",
            &body(6),
            &[],
        ),
    );
    let rep = analyze_snapshots(&before, &spillover, None, &options);
    assert!(rep.blocked, "expected micro-spillover block: {rep:?}");
    assert_eq!(rep.counts.micro_spillovers, 1);
    assert_eq!(rep.signals[0].kind, BloatSignalKind::MicroSpillover);
    assert_eq!(rep.signals[0].kind.code(), "min_spillover_lines");
    assert_eq!(
        rep.signals[0].container_paths,
        vec!["src/gen/heap_decimal.rs", "src/gen/heap_ast.rs"]
    );

    // Case 2: Balanced split (big shrinks to 50, new half has 45) -> passes cleanly.
    let mut balanced = before.clone();
    balanced.symbols.get_mut("sym_big").unwrap().body = body(50);
    balanced.containers.insert(
        "ctr_half".into(),
        make_container("ctr_half", "src/gen/heap_decimal.rs", &["sym_half"]),
    );
    balanced.symbols.insert(
        "sym_half".into(),
        make_symbol(
            "sym_half",
            "ctr_half",
            "function",
            "dec",
            "public",
            &body(45),
            &[],
        ),
    );
    let rep = analyze_snapshots(&before, &balanced, None, &options);
    assert!(!rep.blocked, "balanced split must pass: {rep:?}");
    assert_eq!(rep.counts.micro_spillovers, 0);

    // Case 3: Small file in directory with no near-cap sibling -> passes cleanly.
    let mut calm_dir = before.clone();
    calm_dir.containers.insert(
        "ctr_err".into(),
        make_container("ctr_err", "src/other/error.rs", &["sym_err"]),
    );
    calm_dir.symbols.insert(
        "sym_err".into(),
        make_symbol(
            "sym_err",
            "ctr_err",
            "function",
            "err",
            "public",
            &body(6),
            &[],
        ),
    );
    let rep = analyze_snapshots(&before, &calm_dir, None, &options);
    assert_eq!(rep.counts.micro_spillovers, 0);

    // Case 4: Entrypoint (mod.rs) and test file next to near-cap sibling -> exempt.
    let mut exempt = before.clone();
    exempt.containers.insert(
        "ctr_mod".into(),
        make_container("ctr_mod", "src/gen/mod.rs", &["sym_mod"]),
    );
    exempt.symbols.insert(
        "sym_mod".into(),
        make_symbol(
            "sym_mod",
            "ctr_mod",
            "function",
            "reexport",
            "public",
            &body(3),
            &[],
        ),
    );
    exempt.containers.insert(
        "ctr_test".into(),
        make_container("ctr_test", "src/gen/heap_tests.rs", &["sym_t"]),
    );
    exempt.symbols.insert(
        "sym_t".into(),
        make_symbol(
            "sym_t",
            "ctr_test",
            "function",
            "t",
            "private",
            &body(5),
            &[],
        ),
    );
    let rep = analyze_snapshots(&before, &exempt, None, &options);
    assert_eq!(rep.counts.micro_spillovers, 0);

    // Case 5: No container cap configured -> no-op (zero false alarms).
    let no_cap = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        min_spillover_lines: Some(20),
        ..BloatPolicyOptions::default()
    };
    let rep = analyze_snapshots(&before, &spillover, None, &no_cap);
    assert_eq!(rep.counts.micro_spillovers, 0);
}
