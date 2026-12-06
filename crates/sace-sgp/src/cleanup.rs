//! Cleanup status and atomic retirement/cancellation of committed configuration.

use crate::{SgpServer, ToolRequest, repo_config, to_json};
use sace_engine::cleanup::evaluate_cleanup_gates;
use sace_engine::{CommitMeta, LanguageAdapter, ObjectStore};
use sace_model::{CleanupReport, Commit, RepoPolicy, Snapshot};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusArgs {
    id: Option<String>,
    limit: Option<usize>,
    #[serde(rename = "ref")]
    ref_name: Option<String>,
    tx_id: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetireArgs {
    id: Option<String>,
    message: Option<String>,
    #[serde(rename = "ref")]
    ref_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelArgs {
    id: String,
    reason: String,
    #[serde(rename = "ref")]
    ref_name: Option<String>,
}

pub(crate) fn report_snapshot(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    id: Option<&str>,
    limit: usize,
) -> Result<CleanupReport, String> {
    // @sace-calls report_snapshot
    let config = repo_config::snapshot::load(store, snapshot_id).map_err(|e| e.to_string())?;
    let policy = config.map_or_else(RepoPolicy::default, |config| config.policy);
    require_gate(&policy, id)?;
    if policy.cleanups.is_empty() {
        return Ok(CleanupReport::default());
    }
    let snapshot = store.get_snapshot(snapshot_id).map_err(|e| e.to_string())?;
    Ok(evaluate_cleanup_gates(
        &snapshot,
        &policy.cleanups,
        id,
        limit,
    ))
}

fn require_gate(policy: &RepoPolicy, id: Option<&str>) -> Result<(), String> {
    // @sace-calls require_gate
    if let Some(id) = id
        && !policy.cleanups.iter().any(|gate| gate.id == id)
    {
        return Err(format!("unknown cleanup {id:?}"));
    }
    Ok(())
}

impl SgpServer {
    /// IDs of auto-retiring cleanups that became ready in the supplied commit.
    #[must_use]
    pub fn cleanups_ready_to_retire(store: &dyn ObjectStore, commit: &Commit) -> Vec<String> {
        // @sace-calls cleanups_ready_to_retire
        let Ok(current) = report_snapshot(store, &commit.snapshot_id, None, 0) else {
            return Vec::new();
        };
        if current.ready_to_retire.is_empty() {
            return current.ready_to_retire;
        }
        let previous = commit
            .parents
            .first()
            .and_then(|parent| store.get_commit(parent).ok())
            .and_then(|parent| report_snapshot(store, &parent.snapshot_id, None, 0).ok())
            .unwrap_or_default();
        current
            .ready_to_retire
            .into_iter()
            .filter(|id| !previous.ready_to_retire.contains(id))
            .collect()
    }

    /// Tool names are routed by the `SgpServer` dispatcher.
    pub(crate) fn cleanup_tool(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        request: &ToolRequest,
    ) -> Result<Value, String> {
        // @sace-calls cleanup_tool
        // @sace-calls cleanup_status
        // @sace-calls remove_cleanups
        match request.tool.as_str() {
            "cleanup_status" => to_json(self.cleanup_status(store, &request.params)?),
            "cleanup_retire" => {
                let args: RetireArgs =
                    serde_json::from_value(request.params.clone()).map_err(|e| e.to_string())?;
                let message = args
                    .message
                    .as_deref()
                    .unwrap_or("Retire completed cleanups");
                self.remove_cleanups(
                    store,
                    adapter,
                    &self.author_for(&request.session_id),
                    args.ref_name.as_deref().unwrap_or("main"),
                    args.id.as_deref(),
                    message,
                    None,
                )
            }
            "cleanup_cancel" => {
                if !self.commit_engine.caller_policy_scope().is_admin {
                    return Err("cleanup_cancel requires Admin role".into());
                }
                let args: CancelArgs =
                    serde_json::from_value(request.params.clone()).map_err(|e| e.to_string())?;
                let reason = args.reason.trim();
                if reason.is_empty() {
                    return Err("cleanup_cancel requires a non-empty reason".into());
                }
                let message = format!("cancel-cleanup({}): {reason}", args.id);
                self.remove_cleanups(
                    store,
                    adapter,
                    &self.author_for(&request.session_id),
                    args.ref_name.as_deref().unwrap_or("main"),
                    Some(&args.id),
                    &message,
                    Some(&args.id),
                )
            }
            _ => Err("unknown cleanup tool".into()),
        }
    }

    fn cleanup_status(
        &self,
        store: &dyn ObjectStore,
        params: &Value,
    ) -> Result<CleanupReport, String> {
        let args: StatusArgs = serde_json::from_value(params.clone()).map_err(|e| e.to_string())?;
        let limit = args.limit.unwrap_or(200);
        if let Some(tx_id) = args.tx_id {
            if args.ref_name.is_some() {
                return Err("cleanup_status accepts either ref or tx_id".into());
            }
            let snap = self
                .commit_engine
                .tx_overlay_snapshot(store, tx_id)
                .map_err(|e| e.to_string())?;
            let config = repo_config::snapshot::load_from(&snap).map_err(|e| e.to_string())?;
            let policy = config.map_or_else(RepoPolicy::default, |config| config.policy);
            require_gate(&policy, args.id.as_deref())?;
            return Ok(evaluate_cleanup_gates(
                &snap,
                &policy.cleanups,
                args.id.as_deref(),
                limit,
            ));
        }
        let snap_id = Self::head_snapshot_id(store, args.ref_name.as_deref().unwrap_or("main"))?;
        report_snapshot(store, &snap_id, args.id.as_deref(), limit)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "commit metadata and cleanup authorization are independent inputs"
    )]
    fn remove_cleanups(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        author: &str,
        ref_name: &str,
        id: Option<&str>,
        message: &str,
        cancel_id: Option<&str>,
    ) -> Result<Value, String> {
        let head = store.get_ref(ref_name).map_err(|e| e.to_string())?;
        let snapshot_id = store
            .get_commit(&head)
            .map_err(|e| e.to_string())?
            .snapshot_id;
        let ids = if let Some(id) = cancel_id {
            BTreeSet::from([id.to_owned()])
        } else {
            let report = report_snapshot(store, &snapshot_id, id, 0)?;
            let mut completed = BTreeSet::new();
            for gate in report.cleanups {
                if gate.remaining == 0 {
                    completed.insert(gate.id);
                } else if id.is_some() {
                    return Err(format!(
                        "cleanup {:?} has {} remaining; use sgp cleanup for details",
                        gate.id, gate.remaining
                    ));
                }
            }
            completed
        };
        if ids.is_empty() {
            return Ok(json!({ "retired": [] }));
        }

        let text = repo_config::snapshot::read_text(store, &snapshot_id)?
            .ok_or_else(|| format!("no {}", repo_config::CONFIG_PATH))?;
        let config = repo_config::RepoConfig::parse(&text)
            .map_err(|issues| repo_config::render_issues(repo_config::CONFIG_PATH, &issues))?;
        require_gate(&config.policy, cancel_id)?;
        let edited = remove_blocks(&text, &config.policy, &ids)?;
        let protections =
            Self::load_effective_branch_protections(store, ref_name, self.repo_root.as_deref())?;
        sace_engine::review_packet::check_branch_protection(
            &protections,
            ref_name,
            sace_model::BranchAction::DirectWrite,
        )
        .map_err(|err| err.to_string())?;
        let mut policy = config.policy;
        policy.branch_protections = protections;
        self.commit_engine.set_policy(policy);
        let tx_id = self.begin_from_commit(store, author, ref_name, &head)?;
        // This private transaction can edit only the generated cleanup removal. The caller's
        // token must already cover the config path. A regular call cannot borrow this scope.
        let authenticated_scope = self.commit_engine.caller_policy_scope().clone();
        let mut cleanup_scope = authenticated_scope.clone();
        cleanup_scope.is_admin = true;
        self.commit_engine
            .set_caller_policy_scope(cleanup_scope.clone());
        let result = (|| {
            self.commit_engine
                .check_path_policy(repo_config::CONFIG_PATH)
                .map_err(|e| e.to_string())?;
            cleanup_scope.allow_paths = vec![repo_config::CONFIG_PATH.to_owned()];
            self.commit_engine.set_caller_policy_scope(cleanup_scope);
            self.write_file_tool(
                store,
                adapter,
                &json!({
                    "tx_id": tx_id, "path": repo_config::CONFIG_PATH,
                    "content": edited, "overwrite": true
                }),
                &mut None,
            )?;
            let tx = self
                .commit_engine
                .active_tx(tx_id)
                .ok_or("missing cleanup transaction")?;
            repo_config::snapshot::check_commit_with_cancel(store, tx, cancel_id)
                .map_err(|issues| repo_config::commit_refusal(&issues))?;
            let meta = CommitMeta {
                message: Some(message.to_owned()),
                timestamp_ms: Some(self.clock.0.now_ms()),
            };
            let (commit, _) = self
                .commit_engine
                .commit_with_meta_and_warnings(store, adapter, tx_id, &meta)
                .map_err(|e| e.to_string())?;
            let mut result = json!({ "commit_id": commit.commit_id });
            result[if cancel_id.is_some() {
                "cancelled"
            } else {
                "retired"
            }] = json!(ids);
            Ok(result)
        })();
        self.commit_engine
            .set_caller_policy_scope(authenticated_scope);
        if result.is_err() {
            self.commit_engine
                .abort(store, tx_id)
                .map_err(|e| e.to_string())?;
        }
        result
    }
}

fn remove_blocks(
    text: &str,
    policy: &RepoPolicy,
    ids: &BTreeSet<String>,
) -> Result<String, String> {
    // @sace-calls remove_blocks
    let parts = sace_adapter_config::toml::partition(text).ok_or("invalid sace.toml")?;
    let mut gates = policy.cleanups.iter();
    let mut edited = String::with_capacity(text.len());
    for part in parts {
        if part.kind == "array_table" && part.path == "cleanup" {
            let gate = gates.next().ok_or("unexpected [[cleanup]] block")?;
            if ids.contains(&gate.id) {
                continue;
            }
        }
        edited.push_str(&text[part.start..part.end]);
    }
    if gates.next().is_some() {
        return Err("cannot locate every [[cleanup]] block".into());
    }
    if edited.is_empty() {
        edited.push('\n');
    }
    Ok(edited)
}

/// Check the effective PR snapshot in addition to the active ref, since commit selection can
/// leave out the commit that completed a cleanup.
pub(crate) fn check_export_snapshot(snapshot: &Snapshot) -> Result<(), String> {
    // @sace-calls check_export_snapshot
    let config = repo_config::snapshot::load_from(snapshot).map_err(|e| e.to_string())?;
    let Some(config) = config else {
        return Ok(());
    };
    let report = evaluate_cleanup_gates(snapshot, &config.policy.cleanups, None, 0);
    check_export_report(&report)
}

pub(crate) fn check_export_report(report: &CleanupReport) -> Result<(), String> {
    // @sace-calls check_export_report
    let incomplete: Vec<_> = report
        .cleanups
        .iter()
        .filter(|gate| gate.remaining > 0)
        .map(|gate| format!("{} ({} remaining)", gate.id, gate.remaining))
        .collect();
    if incomplete.is_empty() {
        return Ok(());
    }
    Err(format!(
        "export_pr blocked by incomplete cleanups: {}. Run sgp cleanup for details. \
         Admins can use sgp cleanup cancel <id> --reason \"...\".",
        incomplete.join(", ")
    ))
}
