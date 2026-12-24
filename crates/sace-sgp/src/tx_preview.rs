//! `preview_tx` (issue #61): the full pre-commit validation of an OPEN transaction as a dry run.
//!
//! Mirrors `commit` without committing, closing or mutating the tx: the staged bodies are
//! re-extracted ([`reanalyze_tx_delta`]) and Phase 1 ([`phase1_check_delta`]: core
//! diagnostics, scope uniqueness, the adapter's `validate_scoped`, which includes the
//! cross-language contract checks of the polyglot router) runs at `tx.base`. When `ref` moved
//! since `begin_tx` (`base_stale`), the Phase 2 guards are evaluated against `HEAD` (write and
//! container conflicts, scope collisions with symbols created concurrently, dependencies whose
//! version changed under the tx) and, absent conflicts, Phase 1 runs again at `HEAD`, exactly
//! as `commit` would retry. A tx that passes is also written into the exact bytes of its files,
//! which are then dropped, since a file can refuse that. Failures are reported as data (`would_commit: false`), never as a
//! tool error, so the agent can fix, `rebase_tx` and commit the same tx.

use crate::{SgpServer, tx_param};
use sace_engine::{
    CheckedTx, CommitError, LanguageAdapter, ObjectStore, StoreError, TxHandle,
    check_projected_files, commit_policy_violations, phase1_check_delta, reanalyze_tx_delta,
    same_container_meta,
};
use sace_model::{
    AdapterAdvisory, CallerPolicyScope, Commit, Diagnostic, PolicyViolation, SymbolId,
    SymbolVersion,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Every staged live write whose scope key `(container, parent, namespace, name)` is also held by
/// another live symbol at `snap_id` (not written by the tx) or by another staged write.
fn scope_collisions(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    snap_id: &str,
) -> Result<Vec<Value>, String> {
    let mut members: BTreeMap<&str, Vec<SymbolVersion>> = BTreeMap::new();
    let mut out = Vec::new();
    for (sid, sv) in tx.writes.iter().filter(|(_, sv)| sv.alive) {
        let key = sv.scope_key();
        if !members.contains_key(sv.container_id.as_str()) {
            let live = store
                .container_members_in_snapshot(snap_id, &sv.container_id)
                .map_err(|e| e.to_string())?;
            members.insert(&sv.container_id, live);
        }
        let at_snapshot = members
            .get(sv.container_id.as_str())
            .into_iter()
            .flatten()
            .filter(|o| o.alive && !tx.writes.contains_key(&o.symbol_id))
            .map(|o| (&o.symbol_id, o.scope_key()));
        let staged = tx
            .writes
            .iter()
            .filter(|(oid, o)| o.alive && *oid != sid)
            .map(|(oid, o)| (oid, o.scope_key()));
        for (existing, other_key) in at_snapshot.chain(staged) {
            if other_key == key {
                out.push(json!({
                    "symbol_id": sid,
                    "existing": existing,
                    "key": key,
                }));
            }
        }
    }
    Ok(out)
}

/// The `preview_tx` report of open tx `tx` (see the module docs). Pure with respect to the tx
/// and every ref: it only reads `store`, so a server can run it on a cloned [`TxHandle`] with a
/// read connection, outside its write locks.
pub fn preview_tx_report(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
) -> Value {
    preview_tx_with_context(
        store,
        adapter,
        tx,
        None,
        &CallerPolicyScope::unrestricted_admin(),
    )
}

/// Dependencies of staged writes (not written by `tx`) whose version changed since its base.
fn changed_dependencies(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    head_snapshot: &str,
) -> Result<Vec<Value>, StoreError> {
    let mut referenced_by: BTreeMap<SymbolId, Vec<&SymbolId>> = BTreeMap::new();
    for (sid, sv) in tx.writes.iter().filter(|(_, sv)| sv.alive) {
        for dep in sv.resolved_deps() {
            if !tx.writes.contains_key(&dep) {
                referenced_by.entry(dep).or_default().push(sid);
            }
        }
    }
    let deps: BTreeSet<SymbolId> = referenced_by.keys().cloned().collect();
    let at_base = store.get_symbols_in_snapshot(&tx.base_snapshot_id, &deps)?;
    let at_head = store.get_symbols_in_snapshot(head_snapshot, &deps)?;
    let mut changed = Vec::new();
    for (dep, users) in &referenced_by {
        let (b, h) = (at_base.get(dep), at_head.get(dep).filter(|s| s.alive));
        if b.map(|s| &s.version_hash) != h.map(|s| &s.version_hash) {
            changed.push(json!({
                "symbol_id": dep,
                "previous_version": b.map(|s| &s.version_hash),
                "current_version": h.map(|s| &s.version_hash),
                "contract_changed": b.map(SymbolVersion::face) != h.map(SymbolVersion::face),
                "alive_at_head": h.is_some(),
                "referenced_by": users,
            }));
        }
    }
    Ok(changed)
}

/// [`preview_tx_report`] with the caller's repository checkout root and policy scope so `sace.toml`
/// fallback loading and non-admin policy enforcement match `commit` identically.
pub fn preview_tx_with_context(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    repo_root: Option<&std::path::Path>,
    caller: &CallerPolicyScope,
) -> Value {
    let mut blockers: Vec<String> = Vec::new();
    let mut fail = |what: &str, e: &dyn std::fmt::Display| blockers.push(format!("{what}: {e}"));
    let ids: BTreeSet<SymbolId> = tx.writes.keys().cloned().collect();
    let base_syms = store
        .get_symbols_in_snapshot(&tx.base_snapshot_id, &ids)
        .unwrap_or_else(|e| {
            fail("reading the base snapshot failed", &e);
            BTreeMap::new()
        });
    let (mut created, mut modified, mut deleted) = (0usize, 0usize, 0usize);
    for (sid, sv) in &tx.writes {
        match (base_syms.get(sid).is_some_and(|b| b.alive), sv.alive) {
            (false, true) => created += 1,
            (true, true) => modified += 1,
            (true, false) => deleted += 1,
            (false, false) => {}
        }
    }
    let containers_created = tx
        .container_bases
        .iter()
        .filter(|(cid, base)| base.is_none() && tx.container_writes.contains_key(*cid))
        .count();
    let empty = tx.staged_len() == 0 && tx.order_touched.is_empty();
    if empty {
        fail("nothing staged", &"commit refuses an empty transaction");
    }

    // HEAD of the tx's ref: staleness and the Phase 2 guards.
    let head = store
        .get_ref(&tx.target_ref)
        .and_then(|cid| store.get_commit(&cid));
    let head = match head {
        Ok(c) => Some(c),
        Err(e) => {
            fail("resolving the tx ref failed", &e);
            None
        }
    };
    let head_commit = head.as_ref().map(|c| c.commit_id.clone());
    let base_stale = head.as_ref().is_some_and(|c| c.commit_id != tx.base_commit);
    let check_snap = head
        .as_ref()
        .filter(|_| base_stale)
        .map_or(tx.base_snapshot_id.as_str(), |c| c.snapshot_id.as_str());
    let mut write_conflicts: Vec<&SymbolId> = Vec::new();
    let mut concurrent_creates: Vec<Value> = Vec::new();
    let mut container_conflicts: Vec<&String> = Vec::new();
    let mut stale_contracts: Vec<Value> = Vec::new();
    if let Some(head) = head.as_ref().filter(|_| base_stale) {
        match store.get_symbols_in_snapshot(&head.snapshot_id, &ids) {
            Ok(at_head) => {
                for (sid, sv) in &tx.writes {
                    let base_ver = base_syms.get(sid).map_or(0, |s| s.sym_ver);
                    let head_sv = at_head.get(sid);
                    if base_ver == head_sv.map_or(0, |s| s.sym_ver) {
                        continue;
                    }
                    // `commit`'s guard 1: a concurrent create of the same id and scope key is a
                    // scope collision, any other version change a write conflict.
                    match head_sv {
                        Some(h)
                            if !base_syms.contains_key(sid)
                                && sv.alive
                                && h.alive
                                && h.scope_key() == sv.scope_key() =>
                        {
                            concurrent_creates.push(json!({
                                "symbol_id": sid,
                                "existing": sid,
                                "key": sv.scope_key(),
                            }));
                        }
                        _ => write_conflicts.push(sid),
                    }
                }
            }
            Err(e) => fail("reading HEAD failed", &e),
        }
        // @sace-calls changed_dependencies
        match changed_dependencies(store, tx, &head.snapshot_id) {
            Ok(changed) => stale_contracts = changed,
            Err(e) => fail("reading dependency versions failed", &e),
        }
    }
    if let Some(head) = head.as_ref()
        && !tx.container_bases.is_empty()
    {
        let cids: BTreeSet<String> = tx.container_bases.keys().cloned().collect();
        match store.get_containers_in_snapshot(&head.snapshot_id, &cids) {
            Ok(at_head) => {
                for (cid, base) in &tx.container_bases {
                    if !same_container_meta(base.as_ref(), at_head.get(cid)) {
                        container_conflicts.push(cid);
                    }
                }
            }
            Err(e) => fail("reading HEAD containers failed", &e),
        }
    }
    let mut collisions = scope_collisions(store, tx, check_snap).unwrap_or_else(|e| {
        fail("scope collision check failed", &e);
        Vec::new()
    });
    collisions.extend(concurrent_creates);

    // Phase 1 exactly as `commit` runs it (re-extraction first), at base and, when stale and
    // conflict-free, at HEAD (what `commit` retries on).
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut head_diagnostics: Option<Vec<Diagnostic>> = None;
    let mut adapter_advisory_warnings = Vec::new();
    let mut policy_violations = Vec::new();
    if !empty {
        match reanalyze_tx_delta(store, adapter, tx) {
            Ok(rt) => {
                let base_checked =
                    match phase1_check_delta(store, adapter, &rt, &tx.base_snapshot_id) {
                        Ok(checked) => Some(checked),
                        Err(CommitError::ValidationFailed(diags)) => {
                            diagnostics = diags;
                            None
                        }
                        Err(e) => {
                            fail("phase 1 at the tx base failed", &e);
                            None
                        }
                    };
                let conflict_free = write_conflicts.is_empty() && container_conflicts.is_empty();
                let checked =
                    if let Some(head) = head.as_ref().filter(|_| base_stale && conflict_free) {
                        match phase1_check_delta(store, adapter, &rt, &head.snapshot_id) {
                            Ok(checked) => {
                                head_diagnostics = Some(Vec::new());
                                Some(checked)
                            }
                            Err(CommitError::ValidationFailed(diags)) => {
                                head_diagnostics = Some(diags);
                                None
                            }
                            Err(e) => {
                                fail("phase 1 at HEAD failed", &e);
                                None
                            }
                        }
                    } else {
                        base_checked.filter(|_| !base_stale)
                    };
                // The commit also puts the edits back into the bytes of their files.
                if let (Some(head), Some(checked)) = (&head, &checked)
                    && conflict_free
                    && let Err(e) = check_projected_files(store, adapter, &rt, checked, head)
                {
                    fail("writing the files failed", &e);
                }
                // Judged even when Phase 1 refused the tx, so one report names both.
                if let Some(head) = &head {
                    let checked = checked.as_ref().map(|checked| &checked.checked);
                    // @sace-calls judge_policy
                    match judge_policy(store, adapter, &rt, head, checked, caller, repo_root) {
                        Ok((violations, warnings)) => {
                            policy_violations = violations;
                            adapter_advisory_warnings = warnings;
                        }
                        Err(e) => fail("checking policy at HEAD failed", &e),
                    }
                }
            }
            Err(e) => fail("re-extracting staged bodies failed", &e),
        }
    }
    let (tests_count, fallback, fallback_reason) =
        match crate::runner_impact::find_impacted_tests_in_tx(
            store,
            adapter,
            tx,
            &BTreeSet::new(),
            &[],
        ) {
            Ok(plan) => (
                Some(plan.tests.len()),
                plan.fallback_to_full,
                plan.fallback_reason,
            ),
            Err(e) => (None, true, Some(format!("impact selection failed: {e}"))),
        };
    let config_issues = crate::repo_config::snapshot::check_commit(store, tx)
        .err()
        .unwrap_or_default();
    let needs_rebase = !write_conflicts.is_empty() || !container_conflicts.is_empty();
    let would_commit = blockers.is_empty()
        && policy_violations.is_empty()
        && config_issues.is_empty()
        && diagnostics.is_empty()
        && head_diagnostics.as_ref().is_none_or(Vec::is_empty)
        && !needs_rebase
        && collisions.is_empty();
    let mut report = json!({
        "tx_id": tx.tx_id,
        "would_commit": would_commit,
        "base_stale": base_stale,
        "needs_rebase": needs_rebase,
        "target_ref": tx.target_ref,
        "base_commit": tx.base_commit,
        "head_commit": head_commit,
        "diagnostics": diagnostics,
        "head_diagnostics": head_diagnostics,
        "adapter_advisory_warnings": adapter_advisory_warnings,
        "policy_violation": policy_violations.first(),
        "policy_violations": policy_violations,
        "config_issues": config_issues,
        "scope_collisions": collisions,
        "write_conflicts": write_conflicts,
        "container_conflicts": container_conflicts,
        "stale_contracts": stale_contracts,
        "impacted_tests_count": tests_count,
        "impacted_tests_fallback_to_full": fallback,
        "impacted_tests_fallback_reason": fallback_reason,
        "staged": {
            "symbol_writes": tx.writes.len(),
            "symbols_created": created,
            "symbols_modified": modified,
            "symbols_deleted": deleted,
            "containers_created": containers_created,
            "containers_updated": tx.container_writes.len() - containers_created,
            "containers_deleted": tx.deleted_containers.len(),
            "order_touched_containers": tx.order_touched.len(),
        },
        "blockers": blockers,
        "tx_alive": true,
        "note": "dry run: nothing was committed, the tx and every ref are unchanged; fix the \
                 diagnostics (or rebase_tx on needs_rebase), then commit this same tx",
    });
    // @sace-calls commit_problems
    report["problems"] = json!(commit_problems(&report));
    report
}

impl SgpServer {
    /// `tools/list` entry of `preview_tx`.
    pub(crate) fn preview_tx_tool_schema() -> Value {
        json!({
            "name": "preview_tx",
            "description": "Dry-run YOUR open tx's full pre-commit validation; never commits or closes it. Phase 1 (diagnostics, scope uniqueness, contracts) at tx.base; if base_stale, Phase 2 vs HEAD (conflicts -> needs_rebase, scope_collisions, stale_contracts) + Phase 1 at HEAD (head_diagnostics). Also returns would_commit, base_stale, diagnostics, impacted_tests_count, staged summary",
            "inputSchema": { "type": "object", "required": ["tx_id"], "properties": {
                "tx_id": { "type": "integer" }
            } }
        })
    }

    /// `preview_tx`: [`preview_tx_report`] of open tx `tx_id` (`Err` only for an unknown tx).
    pub(crate) fn preview_tx(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
    ) -> Result<Value, String> {
        let tx_id = tx_param(params);
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        Ok(preview_tx_with_context(
            store,
            adapter,
            tx,
            self.repo_root.as_deref(),
            self.commit_engine.caller_policy_scope(),
        ))
    }
}

/// Every policy violation of `rt` over `head`, plus the adapter's advisory warnings when Phase 1
/// passed (`checked`).
fn judge_policy(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    rt: &TxHandle,
    head: &Commit,
    checked: Option<&CheckedTx>,
    caller: &CallerPolicyScope,
    repo_root: Option<&std::path::Path>,
) -> Result<(Vec<PolicyViolation>, Vec<AdapterAdvisory>), CommitError> {
    let policy = SgpServer::load_repo_policy_at_snapshot(store, &head.snapshot_id, repo_root)
        .map_err(CommitError::PolicyUnavailable)?;
    let no_derived = BTreeMap::new();
    let mut violations = commit_policy_violations(
        store,
        rt,
        &head.snapshot_id,
        checked.map_or(&no_derived, |checked| &checked.derived_writes),
        &policy,
        caller,
        crate::runner_impact::is_test,
        Some(adapter),
    )?;
    let warnings = match checked.map(|checked| checked.check_adapter_advisories(&policy, adapter)) {
        None => Vec::new(),
        Some(Ok(warnings)) => warnings,
        Some(Err(CommitError::PolicyDenied(violation))) => {
            violations.push(*violation);
            Vec::new()
        }
        Some(Err(error)) => return Err(error),
    };
    Ok((violations, warnings))
}

/// Every reason `commit` would refuse the tx of a [`preview_tx_report`] `report`, one line each and
/// each once: diagnostics, policy violations, `sace.toml` issues, collisions and conflicts.
fn commit_problems(report: &Value) -> Vec<String> {
    let text = |value: &Value| {
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned)
    };
    let items = |key: &str| report[key].as_array().into_iter().flatten();
    let mut lines = Vec::new();
    for diagnostic in items("diagnostics").chain(items("head_diagnostics")) {
        let hint = diagnostic["suggestion"]
            .as_str()
            .map_or_else(String::new, |hint| format!(" Hint: {hint}"));
        lines.push(format!(
            "[validation] {}:{}: {}{hint}",
            text(&diagnostic["symbol_id"]),
            diagnostic["line"],
            text(&diagnostic["message"]),
        ));
    }
    for violation in items("policy_violations") {
        lines.push(format!(
            "[{}] {}: {}. {}",
            text(&violation["code"]),
            text(&violation["path"]),
            text(&violation["reason"]),
            text(&violation["fix_hint"]),
        ));
    }
    for issue in items("config_issues") {
        lines.push(format!(
            "[sace_toml] {}: {}",
            text(&issue["key"]),
            text(&issue["message"]),
        ));
    }
    for collision in items("scope_collisions") {
        lines.push(format!(
            "[scope_collision] {} has the same name and scope as {}",
            text(&collision["symbol_id"]),
            text(&collision["existing"]),
        ));
    }
    for id in items("write_conflicts").chain(items("container_conflicts")) {
        lines.push(format!(
            "[conflict] {} changed on the branch since this transaction began; rebase it",
            text(id),
        ));
    }
    for blocker in items("blockers") {
        lines.push(format!("[blocked] {}", text(blocker)));
    }
    let mut seen = BTreeSet::new();
    lines.retain(|line| seen.insert(line.clone()));
    lines
}
