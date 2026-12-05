use super::{
    BudgetCheck, BudgetConfigError, BudgetLimits, BudgetStatus, DEFAULT_CONTINUATION_HINT,
    GuardedReply, MARKER_KEYS, SiteKind, TokenBudget, budget_from_setting, child_token,
    estimate_text_tokens, estimate_tokens, floor_char_boundary, merged_len, pointer_token,
    serialized_len,
};
use serde_json::{Map, Value, json};

/// A budget governed by bytes only (token ceilings far above them).
fn bytes_budget(soft: usize, hard: usize) -> TokenBudget {
    TokenBudget::new(BudgetLimits {
        soft_max_bytes: soft,
        hard_max_bytes: hard,
        soft_max_tokens: usize::MAX / 8,
        hard_max_tokens: usize::MAX / 8,
        ..BudgetLimits::default()
    })
    .unwrap()
}

/// A `search_symbols`-shaped reply with `n` hits.
fn hits(n: usize) -> Value {
    let hits: Vec<Value> = (0..n)
        .map(|i| json!({"symbol_id": format!("sym_{i:05}"), "path": "crates/x/src/lib.rs", "line": i}))
        .collect();
    json!({"ok": true, "result": {"hits": hits, "mode": "exact"}})
}

/// Invariants of every guarded reply: the reported sizes are exact, a truncated reply fits
/// the hard ceiling and carries the marker, and every reported cut resolves to a value of its
/// kind and kept size.
fn assert_guarded(budget: &TokenBudget, reply: &GuardedReply) {
    let text = serde_json::to_string(&reply.value).unwrap();
    assert_eq!(reply.report.final_bytes, text.len());
    assert_eq!(
        reply.report.final_tokens,
        budget.estimate_tokens(&reply.value)
    );
    // Always valid JSON: the serialized reply parses back to the same value.
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), reply.value);
    if !reply.report.is_truncated() {
        return;
    }
    assert_eq!(reply.value["truncated"], json!(true));
    assert_eq!(
        reply.value["omitted_items"],
        json!(reply.report.omitted_items)
    );
    assert_eq!(
        reply.value["total_bytes"],
        json!(reply.report.original_bytes)
    );
    assert!(reply.value["continuation_hint"].is_string());
    if reply.report.status == BudgetStatus::Truncated {
        assert!(
            reply.report.final_bytes <= budget.hard_ceiling_bytes(),
            "{} > {}",
            reply.report.final_bytes,
            budget.hard_ceiling_bytes()
        );
    }
    for site in &reply.report.sites {
        let target = reply
            .value
            .pointer(&site.pointer)
            .unwrap_or_else(|| panic!("dangling site {}", site.pointer));
        match site.kind {
            SiteKind::Array => assert_eq!(target.as_array().map(Vec::len), Some(site.kept)),
            SiteKind::Object => assert_eq!(target.as_object().map(Map::len), Some(site.kept)),
            SiteKind::String => {
                let text = target.as_str().unwrap();
                assert!(text.ends_with(&format!("...[truncated {} bytes]", site.omitted)));
                assert!(text.is_char_boundary(site.kept));
            }
        }
    }
}

#[test]
fn serialized_len_matches_serde_json_exactly() {
    let samples = [
        json!(null),
        json!(true),
        json!(false),
        json!(0),
        json!(-17),
        json!(1.5),
        json!(1e300),
        json!(-0.000_123),
        json!(u64::MAX),
        json!(i64::MIN),
        json!(""),
        json!("plain"),
        json!("quote \" backslash \\ slash / tab \t nl \n cr \r bs \u{8} ff \u{c}"),
        json!("ctl \u{0} \u{1f} del \u{7f}"),
        json!("unicode é 漢 🦀"),
        json!([]),
        json!({}),
        json!([1, [2, [3, {}]], "x"]),
        json!({"a~b/c": {"k\"ey\n": [null, false]}, "z": "é"}),
    ];
    for sample in &samples {
        assert_eq!(
            serialized_len(sample),
            serde_json::to_string(sample).unwrap().len(),
            "{sample}"
        );
    }
}

#[test]
fn token_estimates_round_up() {
    assert_eq!(estimate_text_tokens(""), 0);
    assert_eq!(estimate_text_tokens("abc"), 1);
    assert_eq!(estimate_text_tokens("abcd"), 1);
    assert_eq!(estimate_text_tokens("abcde"), 2);
    // `"ab"` is 4 bytes, `{"a":1}` is 7.
    assert_eq!(estimate_tokens(&json!("ab")), 1);
    assert_eq!(estimate_tokens(&json!({"a": 1})), 2);
    let budget = TokenBudget::new(BudgetLimits {
        bytes_per_token: 3,
        ..BudgetLimits::default()
    })
    .unwrap();
    assert_eq!(budget.estimate_tokens(&json!({"a": 1})), 3);
    assert_eq!(budget.tokens_for_bytes(0), 0);
}

#[test]
fn invalid_limits_are_rejected() {
    let base = BudgetLimits::default();
    let cases = [
        (
            BudgetLimits {
                bytes_per_token: 0,
                ..base
            },
            BudgetConfigError::ZeroBytesPerToken,
        ),
        (
            BudgetLimits {
                soft_max_bytes: 0,
                hard_max_bytes: 0,
                ..base
            },
            BudgetConfigError::ZeroHardLimit,
        ),
        (
            BudgetLimits {
                soft_max_tokens: 0,
                hard_max_tokens: 0,
                ..base
            },
            BudgetConfigError::ZeroHardLimit,
        ),
        (
            BudgetLimits {
                soft_max_bytes: 10,
                hard_max_bytes: 9,
                ..base
            },
            BudgetConfigError::SoftAboveHard {
                unit: "bytes",
                soft: 10,
                hard: 9,
            },
        ),
        (
            BudgetLimits {
                soft_max_tokens: 10,
                hard_max_tokens: 9,
                ..base
            },
            BudgetConfigError::SoftAboveHard {
                unit: "tokens",
                soft: 10,
                hard: 9,
            },
        ),
    ];
    for (limits, expected) in cases {
        let err = TokenBudget::new(limits).unwrap_err();
        assert!(!err.to_string().is_empty());
        assert_eq!(err, expected);
    }
    assert_eq!(TokenBudget::new(base), Ok(TokenBudget::default()));
    assert_eq!(TokenBudget::default().limits(), base);
}

#[test]
fn effective_ceilings_take_the_tighter_of_bytes_and_tokens() {
    let by_tokens = TokenBudget::new(BudgetLimits {
        soft_max_bytes: 1_000,
        hard_max_bytes: 10_000,
        soft_max_tokens: 100,
        hard_max_tokens: 200,
        bytes_per_token: 4,
        ..BudgetLimits::default()
    })
    .unwrap();
    assert_eq!(
        (
            by_tokens.soft_ceiling_bytes(),
            by_tokens.hard_ceiling_bytes()
        ),
        (400, 800)
    );
    let by_bytes = TokenBudget::new(BudgetLimits {
        soft_max_bytes: 300,
        hard_max_bytes: 500,
        soft_max_tokens: 100,
        hard_max_tokens: 200,
        bytes_per_token: 4,
        ..BudgetLimits::default()
    })
    .unwrap();
    assert_eq!(
        (by_bytes.soft_ceiling_bytes(), by_bytes.hard_ceiling_bytes()),
        (300, 500)
    );
    let default = TokenBudget::default();
    assert_eq!(
        (default.soft_ceiling_bytes(), default.hard_ceiling_bytes()),
        (40_000, 100_000)
    );
}

#[test]
fn with_hard_bytes_sets_the_effective_hard_ceiling_exactly() {
    for hard in [1, 3, 1_000, 100_000, 100_001, 1_000_000, 50_000_000] {
        let budget = TokenBudget::with_hard_bytes(hard).unwrap();
        assert_eq!(budget.hard_ceiling_bytes(), hard, "{hard}");
        assert!(budget.soft_ceiling_bytes() <= hard, "{hard}");
    }
    // Above the default token ceiling the byte ceiling still governs.
    let big = TokenBudget::with_hard_bytes(1_000_000).unwrap();
    assert_eq!(big.soft_ceiling_bytes(), 40_000);
    assert_eq!(
        TokenBudget::with_hard_bytes(0),
        Err(BudgetConfigError::ZeroHardLimit)
    );
}

#[test]
fn budget_setting_parses_fail_safe() {
    let default = Some(TokenBudget::default());
    assert_eq!(budget_from_setting(None), default);
    assert_eq!(budget_from_setting(Some("")), default);
    assert_eq!(budget_from_setting(Some("   ")), default);
    assert_eq!(budget_from_setting(Some("lots")), default);
    assert_eq!(budget_from_setting(Some("-5")), default);
    assert_eq!(budget_from_setting(Some("0")), None);
    assert_eq!(budget_from_setting(Some(" 0 ")), None);
    let custom = budget_from_setting(Some(" 250000 ")).unwrap();
    assert_eq!(custom.hard_ceiling_bytes(), 250_000);
}

#[test]
fn small_reply_is_untouched() {
    let budget = bytes_budget(1_000, 2_000);
    let reply = json!({"ok": true, "result": {"hits": [1, 2, 3]}});
    assert_eq!(budget.measure(&reply).check, BudgetCheck::WithinBudget);
    let guarded = budget.enforce(reply.clone(), "");
    assert_eq!(guarded.value, reply);
    assert_eq!(guarded.report.status, BudgetStatus::WithinBudget);
    assert!(!guarded.report.is_truncated());
    assert_eq!(guarded.report.advisory(), None);
    assert_eq!(guarded.report.original_bytes, guarded.report.final_bytes);
    assert_guarded(&budget, &guarded);
}

#[test]
fn reply_between_soft_and_hard_is_untouched_but_flagged() {
    let reply = hits(20);
    let len = serialized_len(&reply);
    let budget = bytes_budget(len - 1, len);
    assert_eq!(budget.measure(&reply).check, BudgetCheck::OverSoftLimit);
    let guarded = budget.enforce(reply.clone(), "");
    assert_eq!(guarded.value, reply);
    assert_eq!(guarded.report.status, BudgetStatus::OverSoftLimit);
    assert!(!guarded.report.is_truncated());
    assert!(
        guarded
            .report
            .advisory()
            .is_some_and(|a| a.contains("soft"))
    );
}

#[test]
fn large_array_keeps_a_prefix_and_reports_the_omission() {
    let reply = hits(1_000);
    let budget = bytes_budget(2_000, 4_000);
    assert_eq!(budget.measure(&reply).check, BudgetCheck::OverHardLimit);
    let hint = "re-run search_symbols with a smaller limit";
    let guarded = budget.enforce(reply.clone(), hint);
    assert_guarded(&budget, &guarded);
    assert_eq!(guarded.report.status, BudgetStatus::Truncated);
    let kept = guarded.value["result"]["hits"].as_array().unwrap();
    assert!(!kept.is_empty() && kept.len() < 1_000);
    assert_eq!(
        kept[..],
        reply["result"]["hits"].as_array().unwrap()[..kept.len()]
    );
    assert_eq!(guarded.report.omitted_items, 1_000 - kept.len());
    assert_eq!(guarded.value["omitted_items"], json!(1_000 - kept.len()));
    assert_eq!(guarded.value["continuation_hint"], json!(hint));
    // Untouched siblings survive.
    assert_eq!(guarded.value["ok"], json!(true));
    assert_eq!(guarded.value["result"]["mode"], json!("exact"));
    assert_eq!(guarded.report.sites.len(), 1);
    assert_eq!(guarded.report.sites[0].pointer, "/result/hits");
    assert_eq!(guarded.report.sites[0].kind, SiteKind::Array);
    let listed = &guarded.value["truncation"]["sites"][0];
    assert_eq!(listed["pointer"], json!("/result/hits"));
    assert_eq!(listed["kind"], json!("array"));
    assert_eq!(listed["omitted"], json!(1_000 - kept.len()));
    assert_eq!(guarded.value["total_bytes"], json!(serialized_len(&reply)));
    assert!(
        guarded
            .report
            .advisory()
            .is_some_and(|a| a.contains("truncated"))
    );
}

#[test]
fn long_string_body_is_cut_at_a_char_boundary() {
    let body = "fn main() { println!(\"é漢🦀\"); }\n".repeat(400);
    let reply = json!({"result": {"path": "src/main.rs", "body": body.clone()}});
    let budget = bytes_budget(1_000, 2_000);
    let guarded = budget.enforce(reply, "");
    assert_guarded(&budget, &guarded);
    assert_eq!(guarded.report.status, BudgetStatus::Truncated);
    let site = &guarded.report.sites[0];
    assert_eq!(guarded.report.sites.len(), 1);
    assert_eq!(
        (site.pointer.as_str(), site.kind),
        ("/result/body", SiteKind::String)
    );
    let cut = guarded.value["result"]["body"].as_str().unwrap();
    assert!(body.starts_with(&cut[..site.kept]));
    assert!(site.kept >= BudgetLimits::default().min_string_bytes);
    assert_eq!(site.kept + site.omitted, body.len());
    assert_eq!(guarded.report.omitted_string_bytes, site.omitted);
    assert_eq!(guarded.report.omitted_items, 0);
    assert_eq!(guarded.value["result"]["path"], json!("src/main.rs"));
    assert_eq!(
        guarded.value["continuation_hint"],
        json!(DEFAULT_CONTINUATION_HINT)
    );
}

#[test]
fn escape_heavy_strings_still_fit() {
    let reply = json!({"log": "\"\\\n".repeat(2_000), "ctl": "\u{1}".repeat(2_000)});
    let budget = bytes_budget(1_000, 4_000);
    let guarded = budget.enforce(reply, "");
    assert_eq!(guarded.report.status, BudgetStatus::Truncated);
    assert_guarded(&budget, &guarded);
    assert_eq!(guarded.report.sites.len(), 2);
}

#[test]
fn non_object_root_is_wrapped_in_an_envelope() {
    let reply = Value::Array((0..500).map(|i| json!(format!("item-{i}"))).collect());
    let budget = bytes_budget(500, 1_000);
    let guarded = budget.enforce(reply.clone(), "");
    assert_guarded(&budget, &guarded);
    assert_eq!(guarded.report.status, BudgetStatus::Truncated);
    let kept = guarded.value["value"].as_array().unwrap();
    assert_eq!(kept[..], reply.as_array().unwrap()[..kept.len()]);
    assert_eq!(guarded.report.sites[0].pointer, "/value");
}

#[test]
fn colliding_marker_keys_force_an_envelope() {
    let reply = json!({"truncated": false, "items": (0..500).collect::<Vec<u32>>()});
    let budget = bytes_budget(500, 1_000);
    let guarded = budget.enforce(reply, "");
    assert_guarded(&budget, &guarded);
    assert_eq!(guarded.value["truncated"], json!(true));
    assert_eq!(guarded.value["value"]["truncated"], json!(false));
    assert_eq!(guarded.report.sites[0].pointer, "/value/items");
}

#[test]
fn wide_nested_objects_are_trimmed_when_nothing_else_can_shrink() {
    let files: Map<String, Value> = (0..400)
        .map(|i| (format!("src/f{i:03}.rs"), json!(i)))
        .collect();
    let reply = json!({"result": {"files": files}});
    let budget = bytes_budget(1_000, 2_000);
    let guarded = budget.enforce(reply, "");
    assert_guarded(&budget, &guarded);
    assert_eq!(guarded.report.status, BudgetStatus::Truncated);
    let site = &guarded.report.sites[0];
    assert_eq!(
        (site.pointer.as_str(), site.kind),
        ("/result/files", SiteKind::Object)
    );
    assert_eq!(site.kept + site.omitted, 400);
    assert_eq!(guarded.report.omitted_items, site.omitted);
    // The first entries (in key order) are the ones kept.
    assert_eq!(guarded.value["result"]["files"]["src/f000.rs"], json!(0));
}

#[test]
fn irreducible_reply_is_replaced_by_the_marker() {
    let root: Map<String, Value> = (0..400).map(|i| (format!("key{i:03}"), json!(i))).collect();
    let budget = bytes_budget(500, 1_000);
    let guarded = budget.enforce(Value::Object(root), "ask for fewer keys");
    assert_eq!(guarded.report.status, BudgetStatus::Replaced);
    assert_guarded(&budget, &guarded);
    assert!(guarded.report.final_bytes <= 1_000);
    assert!(guarded.report.sites.is_empty());
    assert_eq!(guarded.report.omitted_items, 1);
    assert_eq!(
        guarded.value["continuation_hint"],
        json!("ask for fewer keys")
    );
    assert!(
        guarded
            .report
            .advisory()
            .is_some_and(|a| a.contains("replaced"))
    );
}

#[test]
fn tiny_budget_terminates_with_the_marker() {
    let budget = bytes_budget(1, 1);
    let guarded = budget.enforce(hits(50), "");
    assert_eq!(guarded.report.status, BudgetStatus::Replaced);
    assert_guarded(&budget, &guarded);
}

#[test]
fn min_items_floor_is_respected() {
    let budget = TokenBudget::new(BudgetLimits {
        soft_max_bytes: 500,
        hard_max_bytes: 3_000,
        soft_max_tokens: 1_000_000,
        hard_max_tokens: 1_000_000,
        min_items: 10,
        ..BudgetLimits::default()
    })
    .unwrap();
    let guarded = budget.enforce(hits(1_000), "");
    assert_eq!(guarded.report.status, BudgetStatus::Truncated);
    assert_guarded(&budget, &guarded);
    let kept = guarded.value["result"]["hits"]
        .as_array()
        .map_or(0, Vec::len);
    assert!(kept >= 10, "{kept}");
}

#[test]
fn enforcement_is_deterministic_and_fits_across_budgets() {
    let hits: Vec<Value> = (0..300)
        .map(|i| json!({"id": i, "body": "x".repeat(i * 7)}))
        .collect();
    let reply = json!({
        "result": {
            "hits": hits,
            "files": {"a/b~c.rs": "y".repeat(5_000), "plain.rs": "z".repeat(300)},
            "nested": [[1, 2, 3], ["p".repeat(2_000)], (0..200).collect::<Vec<u32>>()],
        }
    });
    for hard in [400, 900, 2_000, 5_000, 20_000, 100_000] {
        let budget = bytes_budget(hard / 2, hard);
        let first = budget.enforce(reply.clone(), "");
        let second = budget.enforce(reply.clone(), "");
        assert_eq!(first, second);
        assert!(first.report.is_truncated(), "{hard}");
        assert_guarded(&budget, &first);
    }
}

#[test]
fn pointer_tokens_are_rfc6901_escaped() {
    assert_eq!(pointer_token("a/b~c"), "a~1b~0c");
    let reply = json!({"dir/with~tilde": {"body": "q".repeat(10_000)}});
    let budget = bytes_budget(1_000, 2_000);
    let guarded = budget.enforce(reply, "");
    assert_guarded(&budget, &guarded);
    assert_eq!(guarded.report.sites[0].pointer, "/dir~1with~0tilde/body");
}

#[test]
fn helpers_handle_edges() {
    assert_eq!(child_token("/a/3/b", "/a"), Some("3"));
    assert_eq!(child_token("/a/3", "/a"), Some("3"));
    assert_eq!(child_token("/a", "/a"), None);
    assert_eq!(child_token("/ab/1", "/a"), None);
    let text = "aé";
    assert_eq!(floor_char_boundary(text, 2), 1);
    assert_eq!(floor_char_boundary(text, 3), 3);
    assert_eq!(floor_char_boundary(text, 99), 3);
    let marker: Map<String, Value> = [("k".to_owned(), json!(1))].into_iter().collect();
    assert_eq!(
        merged_len(2, true, &marker),
        serde_json::to_string(&json!({"k": 1})).unwrap().len()
    );
    assert_eq!(
        merged_len(7, false, &marker),
        serde_json::to_string(&json!({"a": 1, "k": 1}))
            .unwrap()
            .len()
    );
}

#[test]
fn marker_keys_match_what_the_marker_writes() {
    let truncated = bytes_budget(500, 1_000).enforce(hits(500), "");
    assert_eq!(truncated.report.status, BudgetStatus::Truncated);
    let replaced = bytes_budget(1, 1).enforce(hits(50), "");
    assert_eq!(replaced.report.status, BudgetStatus::Replaced);
    for guarded in [&truncated, &replaced] {
        for key in MARKER_KEYS {
            assert!(guarded.value.get(key).is_some(), "{key}");
        }
    }
    assert_eq!(
        replaced.value.as_object().map(Map::len),
        Some(MARKER_KEYS.len())
    );
}

#[test]
fn report_serializes_for_warning_payloads() {
    let guarded = bytes_budget(500, 1_000).enforce(hits(500), "");
    let report = serde_json::to_value(&guarded.report).unwrap();
    assert_eq!(report["status"], json!("truncated"));
    assert_eq!(report["sites"][0]["kind"], json!("array"));
    assert_eq!(report["sites"][0]["pointer"], json!("/result/hits"));
}
