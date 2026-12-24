//! The native `sgp` terminal CLI (#293): plain-text verbs over the hosted SGP endpoint.
//!
//! `sgp grep foo`, `sgp read @s1`, `sgp edit @s1 <<'EOF'`, `sgp diff`, `sgp commit -m msg` each
//! build one SGP pipeline, so a shell user never hand-escapes JSON. Three pieces make that work:
//!
//! - a dedicated std-only argument parser ([`parse`]) that supports `--` passthrough
//!   (`sgp test -- cargo test -p foo`), short options (`-m`), `--flag=value`, repeatable options
//!   and values that start with a dash (`sgp edit @s1 --old --flag --new --other`);
//! - a sticky SGP session: the `X-Sace-Session` and the open `tx_id` persist per
//!   `(origin, repo, session key)` under `<sace home>/sgp-sessions/`, so `@sN` handles and
//!   transaction ownership survive across invocations, and a `SESSION_NOT_FOUND` (`-32002`)
//!   opens a fresh session once transparently;
//! - compact plain-text renderers (`path:line  @sN  name  detail`, raw source, unified diffs, test
//!   pass/fail with an output tail); `--json` prints the raw tool reply instead.

mod args;
mod followed_ref;
mod handles;
mod log;
mod output;
mod plan;
mod progress;
mod session;
mod suggest;
mod test_wait;
mod tx_admin;
mod watch;

use super::Result;
use args::{Global, Parsed, USAGE, UsageError, command_index, parse, usage};
use output::{render, render_tx_status};
use plan::{Plan, plan, read_stdin_input};
use serde_json::{Value, json};
use session::{
    SessionState, SgpSession, can_retry_after_tx_loss, resolve_target, session_key, session_path,
    tx_block,
};
use std::process::ExitCode;

/// Exit code of a usage error (bad flags or arguments).
const USAGE_EXIT: u8 = 2;

async fn run(parsed: &Parsed) -> Result<bool> {
    let global = Global::from_parsed(parsed)?;
    let wait = test_wait::wait_budget(parsed, |name| std::env::var(name).ok())?;
    let home = super::home()?;
    if parsed.command == "watch" {
        // @sace-calls run
        return watch::run(&home, &global, parsed).await;
    }
    let tx_admin_action = tx_admin::parse_tx_admin_action(parsed)?;
    let key = session_key(global.session.as_deref(), |name| std::env::var(name).ok());
    let target = resolve_target(&home, &global).await?;
    if parsed.command == "log" {
        return log::run(&home, &global, &target, &key, parsed).await;
    }
    if let Some(action) = tx_admin_action {
        if global.no_tx
            && matches!(
                action,
                tx_admin::TxAdminAction::Adopt { .. } | tx_admin::TxAdminAction::Abort { .. }
            )
        {
            return Err(usage("--no-tx cannot adopt or abort a transaction"));
        }
        // @sace-calls run
        return tx_admin::run(&home, &global, &target, &key, &action).await;
    }
    if parsed.command == "status"
        || (parsed.command == "tx"
            && parsed
                .positional
                .first()
                .is_none_or(|action| action == "status"))
    {
        let path = session_path(&home, &target.origin, &target.repo, &key);
        let state = SessionState::load(&path);
        if global.json {
            println!("{}", serde_json::to_string(&state)?);
        } else {
            print!("{}", render_tx_status(state.as_ref(), &key));
        }
        return Ok(true);
    }
    let export_branch = if parsed.command == "export-git"
        || (parsed.command == "pr" && parsed.flag("export-only"))
    {
        parsed.value("branch")
    } else {
        None
    };
    if export_branch.is_some() && global.ref_name.is_some() {
        return Err(usage(format!(
            "use either --branch or --ref with `sgp {}`, not both",
            parsed.command
        )));
    }
    let api = target.api_client()?;
    let repo = target.repo.clone();
    let mut session = SgpSession::open(&home, target, &key)?;
    let open_tx = global.tx.or(session.state.tx_id).filter(|_| !global.no_tx);
    if let (Some(tx_id), Some(wanted)) = (open_tx, global.ref_name.as_deref()) {
        // @sace-calls require_tx_on_ref
        tx_ref::require_tx_on_ref(&api, &repo, tx_id, wanted).await?;
    }
    let has_tx = open_tx.is_some();
    let plan = plan(parsed, has_tx, &read_stdin_input)?;
    // What a raw pipeline names itself counts like the options.
    let names = |field: &str| matches!(&plan, Plan::Raw(raw) if !raw["tx"][field].is_null());
    let names_ref = global.ref_name.is_some() || export_branch.is_some() || names("ref");
    let names_tx = global.tx.is_some() || names("tx_id");
    let build = |state: &SessionState| -> Result<Value> {
        // @sace-calls build_pipeline_payload
        let payload = build_pipeline_payload(&plan, &global, state, export_branch);
        // @sace-calls refuse_write
        followed_ref::refuse_write(state, &payload, names_ref || names_tx)?;
        Ok(payload)
    };
    session.names_ref = names_ref;
    let allow_retry_without_tx = can_retry_after_tx_loss(parsed)
        || (parsed.command == "pr" && parsed.flag("export-only"))
        || (parsed.command == "analyze"
            && parsed
                .positional
                .first()
                .is_some_and(|mode| mode == "split"));
    let record_ref = export_branch.is_none();
    let started = tokio::time::Instant::now();
    let (body, pipeline_ok) = test_wait::call_with_wait(
        async || {
            session
                .call(
                    &build,
                    !global.no_tx,
                    record_ref,
                    allow_retry_without_tx,
                    parsed.command,
                )
                .await
        },
        test_wait::Waiter {
            budget: wait,
            sleep: async |delay| tokio::time::sleep(delay).await,
            elapsed: || started.elapsed(),
            emit: |line| eprintln!("{line}"),
        },
    )
    .await?;
    let rendered = render(parsed.command, &body, pipeline_ok, global.json);
    print!("{}", rendered.stdout);
    eprint!("{}", rendered.stderr);
    Ok(rendered.ok)
}

/// `sgp [options] <command> [args]`: the native SGP terminal client.
pub fn sgp_entry(args: &[String]) -> ExitCode {
    if let Some(at) = command_index(args)
        && args[at] == "hook-guard"
    {
        return super::hook_guard::entry(&args[at + 1..]);
    }
    if args.iter().any(|arg| arg == "-V" || arg == "--version") && command_index(args).is_none() {
        println!("sgp {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let parsed = match parse(args) {
        Ok(parsed) if parsed.command == "help" || parsed.flag("help") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("sgp: {error}");
            return ExitCode::from(USAGE_EXIT);
        }
    };
    crate::tls::install_crypto_provider();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("sgp: cannot start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(&parsed)) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            // A network failure outside the sticky session (target resolution, `sgp tx` admin
            // calls) also says what happened to the staged transaction.
            let error = super::client_net::with_sgp_tx_note(error, parsed.command, None);
            eprintln!("sgp: {error}");
            if error.is::<UsageError>() {
                ExitCode::from(USAGE_EXIT)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod token_origin_tests;

#[cfg(test)]
mod tx_admin_tests;

#[cfg(test)]
mod ux_307_tests;

#[cfg(test)]
mod suggest_tests;

#[cfg(test)]
mod test_wait_tests;

mod replace;

/// Build the final JSON-RPC `sgp` request payload, injecting the sticky `tx` block (or active
/// `tx_id` when a raw `sgp run` pipeline omits both `tx.tx_id` and `tx.ref` and `--no-tx` is not set).
fn build_pipeline_payload(
    plan: &Plan,
    global: &Global,
    state: &SessionState,
    export_branch: Option<&str>,
) -> Value {
    // @sace-calls build_pipeline_payload
    // @sace-calls tx_block
    let tx = tx_block(global, state, export_branch);
    match plan {
        Plan::Steps(steps) => json!({"tx": tx, "steps": steps}),
        Plan::Raw(payload) => {
            let mut payload = payload.clone();
            if let Some(fields) = payload.as_object_mut() {
                match fields.get_mut("tx") {
                    None | Some(Value::Null) => {
                        fields.insert("tx".into(), tx);
                    }
                    Some(Value::Object(tx_obj)) => {
                        let has_tx_id = tx_obj.get("tx_id").is_some_and(|v| !v.is_null());
                        let has_ref = tx_obj.get("ref").is_some_and(|v| !v.is_null());
                        if !has_tx_id && !has_ref {
                            if !global.no_tx
                                && let Some(id) = global.tx.or(state.tx_id)
                            {
                                tx_obj.insert("tx_id".into(), json!(id));
                            }
                            if let Some(ref_name) = export_branch
                                .or(global.ref_name.as_deref())
                                .or(state.ref_name.as_deref())
                            {
                                tx_obj.insert("ref".into(), json!(ref_name));
                            }
                        }
                    }
                    Some(_) => {}
                }
            }
            payload
        }
        Plan::TxStatus => json!({"tx": tx, "steps": []}),
    }
}

mod tx_ref;

#[cfg(test)]
mod commit_feedback_tests;

#[cfg(test)]
mod branch_tests;
