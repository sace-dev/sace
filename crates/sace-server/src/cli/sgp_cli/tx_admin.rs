//! Admin cross-session transaction inspection, export, handoff (`adopt`), and cleanup (#318).

use super::super::Result;
use super::super::client::LocalDaemonClient;
use super::args::{Global, Parsed, usage};
use super::session::{SessionState, Target, session_path};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::path::{Component, Path, PathBuf};

/// REST-backed `sgp tx` admin / cross-session subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TxAdminAction {
    List,
    Show {
        tx_id: String,
    },
    Diff {
        tx_id: String,
        prefix: Option<String>,
    },
    Adopt {
        tx_id: String,
        force: bool,
    },
    Export {
        tx_id: String,
        out_dir: Option<String>,
    },
    Abort {
        tx_id: String,
    },
}

fn validate_tx_id(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || !trimmed.bytes().all(|b| b.is_ascii_graphic())
        || trimmed
            .bytes()
            .any(|b| matches!(b, b'/' | b'\\' | b'?' | b'#' | b'&' | b'%'))
    {
        return Err(usage(format!("invalid transaction id `{raw}`")));
    }
    Ok(trimmed.to_owned())
}

fn reject_unused_flags(
    action: &str,
    force: bool,
    out: Option<&str>,
    prefix: Option<&str>,
) -> Result<()> {
    if force {
        return Err(usage(format!(
            "--force is only valid with `sgp tx adopt <id>`, not `sgp tx {action}`"
        )));
    }
    if out.is_some() {
        return Err(usage(format!(
            "--out is only valid with `sgp tx export <id>`, not `sgp tx {action}`"
        )));
    }
    if prefix.is_some() {
        return Err(usage(format!(
            "--prefix is only valid with `sgp tx diff <id>`, not `sgp tx {action}`"
        )));
    }
    Ok(())
}

/// Classify `sgp tx ...` into a REST-backed [`TxAdminAction`], or `Ok(None)` for the existing
/// sticky-session `status`, `rebase`, and argumentless `abort` paths.
pub(super) fn parse_tx_admin_action(parsed: &Parsed) -> Result<Option<TxAdminAction>> {
    if parsed.command != "tx" {
        return Ok(None);
    }
    let action = parsed.positional.first().map_or("status", String::as_str);
    let id_arg = parsed.positional.get(1).map(String::as_str);
    let force = parsed.flag("force");
    let out = parsed.value("out");
    let prefix = parsed.value("prefix");

    match action {
        "status" | "rebase" => {
            if let Some(extra) = id_arg {
                return Err(usage(format!(
                    "`sgp tx {action}` does not take a transaction id (got `{extra}`)"
                )));
            }
            reject_unused_flags(action, force, out, prefix)?;
            Ok(None)
        }
        "abort" => {
            reject_unused_flags(action, force, out, prefix)?;
            match id_arg {
                None => Ok(None),
                Some(raw) => Ok(Some(TxAdminAction::Abort {
                    tx_id: validate_tx_id(raw)?,
                })),
            }
        }
        "list" => {
            if let Some(extra) = id_arg {
                return Err(usage(format!(
                    "`sgp tx list` does not take an argument (got `{extra}`)"
                )));
            }
            reject_unused_flags(action, force, out, prefix)?;
            Ok(Some(TxAdminAction::List))
        }
        "show" => {
            reject_unused_flags(action, force, out, prefix)?;
            let raw = id_arg.ok_or_else(|| usage("`sgp tx show` requires a transaction id"))?;
            Ok(Some(TxAdminAction::Show {
                tx_id: validate_tx_id(raw)?,
            }))
        }
        "diff" => {
            reject_unused_flags(action, force, out, None)?;
            let raw = id_arg.ok_or_else(|| usage("`sgp tx diff` requires a transaction id"))?;
            Ok(Some(TxAdminAction::Diff {
                tx_id: validate_tx_id(raw)?,
                prefix: prefix.map(str::to_owned),
            }))
        }
        "adopt" => {
            reject_unused_flags(action, false, out, prefix)?;
            let raw = id_arg.ok_or_else(|| usage("`sgp tx adopt` requires a transaction id"))?;
            Ok(Some(TxAdminAction::Adopt {
                tx_id: validate_tx_id(raw)?,
                force,
            }))
        }
        "export" => {
            reject_unused_flags(action, force, None, prefix)?;
            let raw = id_arg.ok_or_else(|| usage("`sgp tx export` requires a transaction id"))?;
            Ok(Some(TxAdminAction::Export {
                tx_id: validate_tx_id(raw)?,
                out_dir: out.map(str::to_owned),
            }))
        }
        other => Err(usage(format!(
            "`sgp tx` takes status, list, show, diff, adopt, export, abort or rebase, not `{other}`"
        ))),
    }
}

fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn safe_relative_path(raw: &str) -> Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err("exported file path is empty or contains NUL".into());
    }
    let path = Path::new(raw);
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("refusing unsafe exported file path `{raw}`").into());
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("refusing empty exported file path `{raw}`").into());
    }
    Ok(clean)
}

pub(super) fn write_export_bundle(out_dir: &Path, tx_id: &str, export: &Value) -> Result<Value> {
    std::fs::create_dir_all(out_dir)?;
    let patch_path = out_dir.join(format!("tx-{tx_id}.patch"));
    let unified = export["unified_diff"].as_str().unwrap_or_default();
    std::fs::write(&patch_path, unified)?;

    let files_root = out_dir.join("files");
    let mut files_written = Vec::new();
    let mut deleted_files = Vec::new();
    for entry in export["files"].as_array().into_iter().flatten() {
        let Some(raw_path) = entry["path"].as_str() else {
            continue;
        };
        let rel = safe_relative_path(raw_path)?;
        let status = entry["status"].as_str().unwrap_or("modified");
        if status == "deleted" {
            deleted_files.push(raw_path.to_owned());
            continue;
        }
        if let Some(content) = entry["content"].as_str() {
            let dest = files_root.join(&rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&dest, content)?;
            files_written.push(raw_path.to_owned());
        }
    }

    let manifest_path = out_dir.join("manifest.json");
    let manifest = json!({
        "engine_tx_id": export["engine_tx_id"],
        "durable_tx_id": export["durable_tx_id"],
        "agent_id": export["agent_id"],
        "session_id": export["session_id"],
        "ref_name": export["ref_name"],
        "base_commit": export["base_commit"],
        "base_snapshot_id": export["base_snapshot_id"],
        "summary": export["summary"],
        "files_written": files_written,
        "deleted_files": deleted_files,
    });
    std::fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;
    Ok(json!({
        "ok": true,
        "out_dir": out_dir.display().to_string(),
        "patch_path": patch_path.display().to_string(),
        "manifest_path": manifest_path.display().to_string(),
        "files_written": files_written,
        "deleted_files": deleted_files,
    }))
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{}s", ms / 1_000)
    } else {
        format!("{}m{}s", ms / 60_000, (ms % 60_000) / 1_000)
    }
}

pub(super) fn render_tx_list(body: &Value) -> String {
    let txs = body["txs"].as_array().map_or(&[][..], Vec::as_slice);
    if txs.is_empty() {
        return "no open transactions\n".to_owned();
    }
    let mut out = String::new();
    for tx in txs {
        let id = tx["engine_tx_id"].as_u64().map_or_else(
            || tx["tx_id"].as_str().unwrap_or("-").to_owned(),
            |n| n.to_string(),
        );
        let agent = tx["agent_id"].as_str().unwrap_or("-");
        let ref_name = tx["ref_name"].as_str().unwrap_or("-");
        let state = tx["state"].as_str().unwrap_or("open");
        let staged = tx["staged_symbols_count"].as_u64().unwrap_or(0);
        let lease = if tx["lease_expired"] == true {
            "expired".to_owned()
        } else {
            format!(
                "lease {} left",
                format_duration_ms(tx["lease_remaining_ms"].as_u64().unwrap_or(0))
            )
        };
        let idle = format_duration_ms(tx["idle_ms"].as_u64().unwrap_or(0));
        let _ = writeln!(
            out,
            "tx {id}  agent={agent}  ref={ref_name}  state={state}  staged={staged}  {lease}  idle={idle}"
        );
    }
    out
}

pub(super) fn render_tx_show(body: &Value) -> String {
    let tx = &body["tx"];
    let mut out = String::new();
    if let Some(engine_id) = tx["engine_tx_id"].as_u64() {
        let _ = writeln!(
            out,
            "tx {engine_id} (durable {})",
            tx["tx_id"].as_str().unwrap_or("-")
        );
    } else {
        let _ = writeln!(out, "tx {}", tx["tx_id"].as_str().unwrap_or("-"));
    }
    let _ = writeln!(out, "owner:   {}", tx["agent_id"].as_str().unwrap_or("-"));
    if let Some(session) = tx["session_id"].as_str() {
        let _ = writeln!(out, "session: {session}");
    }
    if let Some(ref_name) = tx["ref_name"].as_str() {
        let _ = writeln!(out, "ref:     {ref_name}");
    }
    if let Some(commit) = tx["base_commit"].as_str() {
        let _ = writeln!(out, "base:    {commit}");
    }
    let _ = writeln!(
        out,
        "state:   {} (lease {} left, idle {})",
        tx["state"].as_str().unwrap_or("open"),
        format_duration_ms(tx["lease_remaining_ms"].as_u64().unwrap_or(0)),
        format_duration_ms(tx["idle_ms"].as_u64().unwrap_or(0)),
    );
    let syms = tx["staged_symbols"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let _ = writeln!(out, "staged symbols ({}):", syms.len());
    for sym in syms {
        let path = sym["path"].as_str().unwrap_or("?");
        let name = sym["name"].as_str().unwrap_or("-");
        let status = sym["status"].as_str().unwrap_or("modified");
        let _ = writeln!(out, "  [{status}] {path}::{name}");
    }
    out
}

fn record_adopted_session(
    home: &Path,
    target: &Target,
    key: &str,
    session_header: &str,
    body: &Value,
) -> Result<()> {
    let path = session_path(home, &target.origin, &target.repo, key);
    let mut state = SessionState::load(&path).unwrap_or_else(|| SessionState {
        repo_id: target.repo.clone(),
        origin: target.origin.clone(),
        session_key: key.to_owned(),
        ..SessionState::default()
    });
    state.session_id = Some(session_header.to_owned());
    if let Some(engine_id) = body.pointer("/tx/engine_tx_id").and_then(Value::as_u64) {
        state.tx_id = Some(engine_id);
    }
    if let Some(ref_name) = body.pointer("/tx/ref_name").and_then(Value::as_str) {
        state.ref_name = Some(ref_name.to_owned());
    }
    state.save(&path)
}

fn clear_aborted_session(home: &Path, target: &Target, key: &str, tx_id: &str) {
    let path = session_path(home, &target.origin, &target.repo, key);
    if let Some(mut state) = SessionState::load(&path)
        && tx_id
            .parse::<u64>()
            .ok()
            .is_some_and(|id| state.tx_id == Some(id))
    {
        state.tx_id = None;
        let _ = state.save(&path);
    }
}

/// Execute one REST-backed `sgp tx` admin command.
pub(super) async fn run(
    home: &Path,
    global: &Global,
    target: &Target,
    key: &str,
    action: &TxAdminAction,
) -> Result<bool> {
    // @sace-calls api_client
    let client = target.api_client()?;
    // @sace-calls run_with_client
    run_with_client(home, global, target, key, action, &client).await
}

pub(super) async fn run_with_client(
    home: &Path,
    global: &Global,
    target: &Target,
    key: &str,
    action: &TxAdminAction,
    client: &LocalDaemonClient,
) -> Result<bool> {
    let repo = &target.repo;
    match action {
        TxAdminAction::List => {
            let body = client.get(&format!("/v1/repos/{repo}/tx")).await?;
            if global.json {
                println!("{}", serde_json::to_string(&body)?);
            } else {
                print!("{}", render_tx_list(&body));
            }
            Ok(true)
        }
        TxAdminAction::Show { tx_id } => {
            let body = client.get(&format!("/v1/repos/{repo}/tx/{tx_id}")).await?;
            if global.json {
                println!("{}", serde_json::to_string(&body)?);
            } else {
                print!("{}", render_tx_show(&body));
            }
            Ok(true)
        }
        TxAdminAction::Diff { tx_id, prefix } => {
            let url = match prefix {
                Some(p) => format!(
                    "/v1/repos/{repo}/tx/{tx_id}/diff?path={}",
                    percent_encode_query(p)
                ),
                None => format!("/v1/repos/{repo}/tx/{tx_id}/diff"),
            };
            let body = client.get(&url).await?;
            if global.json {
                println!("{}", serde_json::to_string(&body)?);
            } else {
                let diff = body
                    .pointer("/result/unified_diff")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if diff.is_empty() {
                    eprintln!("no changes");
                } else {
                    print!("{diff}");
                    if !diff.ends_with('\n') {
                        println!();
                    }
                }
            }
            Ok(true)
        }
        TxAdminAction::Adopt { tx_id, force } => {
            let path = session_path(home, &target.origin, &target.repo, key);
            let session_header = SessionState::load(&path)
                .and_then(|s| s.session_id)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| key.to_owned());
            let body = client
                .post(
                    &format!("/v1/repos/{repo}/tx/{tx_id}/adopt"),
                    &json!({ "force": force, "session_id": session_header }),
                )
                .await?;
            record_adopted_session(home, target, key, &session_header, &body)?;
            if global.json {
                println!("{}", serde_json::to_string(&body)?);
            } else {
                let adopted_id = body
                    .pointer("/tx/engine_tx_id")
                    .and_then(Value::as_u64)
                    .map_or_else(|| tx_id.clone(), |n| n.to_string());
                let prev = body
                    .pointer("/previous_owner/agent_id")
                    .and_then(Value::as_str)
                    .unwrap_or("-");
                let ref_name = body
                    .pointer("/tx/ref_name")
                    .and_then(Value::as_str)
                    .unwrap_or("main");
                println!(
                    "adopted tx {adopted_id} (from {prev}) on {ref_name}; active in session {key}"
                );
            }
            Ok(true)
        }
        TxAdminAction::Export { tx_id, out_dir } => {
            let body = client
                .get(&format!("/v1/repos/{repo}/tx/{tx_id}/export"))
                .await?;
            let export = &body["export"];
            if let Some(dir) = out_dir {
                let summary = write_export_bundle(Path::new(dir), tx_id, export)?;
                if global.json {
                    println!("{}", serde_json::to_string(&summary)?);
                } else {
                    let count = summary["files_written"].as_array().map_or(0, Vec::len);
                    println!(
                        "exported tx {tx_id} to {} ({count} file(s), patch {})",
                        summary["out_dir"].as_str().unwrap_or(dir),
                        summary["patch_path"].as_str().unwrap_or("-")
                    );
                }
            } else if global.json {
                println!("{}", serde_json::to_string(&body)?);
            } else {
                let diff = export["unified_diff"].as_str().unwrap_or_default();
                if diff.is_empty() {
                    eprintln!("no changes");
                } else {
                    print!("{diff}");
                    if !diff.ends_with('\n') {
                        println!();
                    }
                }
            }
            Ok(true)
        }
        TxAdminAction::Abort { tx_id } => {
            // @sace-calls delete
            let body = client
                .delete(&format!("/v1/repos/{repo}/tx/{tx_id}"))
                .await?;
            clear_aborted_session(home, target, key, tx_id);
            if global.json {
                println!("{}", serde_json::to_string(&body)?);
            } else {
                println!("aborted tx {tx_id}");
            }
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::sgp_cli::args::parse;

    fn mk(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parse_tx_admin_actions_and_flag_validation() -> Result<()> {
        assert_eq!(parse_tx_admin_action(&parse(&mk(&["tx"]))?)?, None);
        assert_eq!(
            parse_tx_admin_action(&parse(&mk(&["tx", "status"]))?)?,
            None
        );
        assert_eq!(
            parse_tx_admin_action(&parse(&mk(&["tx", "rebase"]))?)?,
            None
        );
        assert_eq!(parse_tx_admin_action(&parse(&mk(&["tx", "abort"]))?)?, None);

        assert_eq!(
            parse_tx_admin_action(&parse(&mk(&["tx", "list"]))?)?,
            Some(TxAdminAction::List)
        );
        assert_eq!(
            parse_tx_admin_action(&parse(&mk(&["tx", "show", "42"]))?)?,
            Some(TxAdminAction::Show { tx_id: "42".into() })
        );
        assert_eq!(
            parse_tx_admin_action(&parse(&mk(&["tx", "diff", "42", "--prefix", "src/"]))?)?,
            Some(TxAdminAction::Diff {
                tx_id: "42".into(),
                prefix: Some("src/".into()),
            })
        );
        assert_eq!(
            parse_tx_admin_action(&parse(&mk(&["tx", "adopt", "42", "--force"]))?)?,
            Some(TxAdminAction::Adopt {
                tx_id: "42".into(),
                force: true,
            })
        );
        assert_eq!(
            parse_tx_admin_action(&parse(&mk(&["tx", "export", "42", "--out", "/tmp/out"]))?)?,
            Some(TxAdminAction::Export {
                tx_id: "42".into(),
                out_dir: Some("/tmp/out".into()),
            })
        );
        assert_eq!(
            parse_tx_admin_action(&parse(&mk(&["tx", "abort", "tx_abc"]))?)?,
            Some(TxAdminAction::Abort {
                tx_id: "tx_abc".into(),
            })
        );

        for bad in [
            &["tx", "show"][..],
            &["tx", "diff"][..],
            &["tx", "adopt"][..],
            &["tx", "export"][..],
            &["tx", "list", "42"][..],
            &["tx", "list", "--force"][..],
            &["tx", "show", "42", "--force"][..],
            &["tx", "adopt", "42", "--out", "/tmp/x"][..],
            &["tx", "show", "../etc"][..],
            &["tx", "abort", "a/b"][..],
            &["tx", "explode"][..],
        ] {
            assert!(parse_tx_admin_action(&parse(&mk(bad))?).is_err(), "{bad:?}");
        }
        Ok(())
    }

    #[test]
    fn write_export_bundle_writes_patch_manifest_and_blocks_traversal() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("sace-tx-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let export = json!({
            "engine_tx_id": 7,
            "durable_tx_id": "tx_001",
            "agent_id": "worker-1",
            "session_id": "sgp:demo:worker-1:s1",
            "ref_name": "main",
            "base_commit": "cmt_1",
            "base_snapshot_id": "snap_1",
            "summary": { "files_changed": 2 },
            "unified_diff": "diff --git a/src/lib.rs b/src/lib.rs\n+fn rescued() {}\n",
            "files": [
                { "path": "src/lib.rs", "status": "modified", "content": "fn rescued() {}\n" },
                { "path": "src/old.rs", "status": "deleted", "content": null }
            ]
        });
        let report = write_export_bundle(&dir, "7", &export)?;
        assert_eq!(report["files_written"], json!(["src/lib.rs"]));
        assert_eq!(report["deleted_files"], json!(["src/old.rs"]));
        assert_eq!(
            std::fs::read_to_string(dir.join("files/src/lib.rs"))?,
            "fn rescued() {}\n"
        );
        assert!(std::fs::read_to_string(dir.join("tx-7.patch"))?.contains("fn rescued()"));
        assert!(dir.join("manifest.json").exists());

        let hostile = json!({
            "unified_diff": "",
            "files": [{ "path": "../escape.rs", "status": "created", "content": "evil" }]
        });
        assert!(write_export_bundle(&dir, "7", &hostile).is_err());
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn renderers_format_list_and_show_cleanly() {
        let empty = render_tx_list(&json!({ "txs": [] }));
        assert_eq!(empty, "no open transactions\n");

        let list = render_tx_list(&json!({
            "txs": [{
                "tx_id": "tx_1",
                "engine_tx_id": 9,
                "agent_id": "worker-a",
                "ref_name": "main",
                "state": "open",
                "staged_symbols_count": 3,
                "lease_remaining_ms": 65_000,
                "lease_expired": false,
                "idle_ms": 5_000,
            }]
        }));
        assert!(list.contains("tx 9") && list.contains("worker-a") && list.contains("staged=3"));

        let show = render_tx_show(&json!({
            "tx": {
                "tx_id": "tx_1",
                "engine_tx_id": 9,
                "agent_id": "worker-a",
                "session_id": "sgp:demo:worker-a:s1",
                "ref_name": "main",
                "base_commit": "cmt_abc",
                "state": "open",
                "lease_remaining_ms": 65_000,
                "idle_ms": 5_000,
                "staged_symbols": [{ "path": "src/lib.rs", "name": "foo", "status": "modified" }]
            }
        }));
        assert!(
            show.contains("tx 9 (durable tx_1)") && show.contains("[modified] src/lib.rs::foo")
        );
    }
}
