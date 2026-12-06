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
mod output;
mod plan;
mod progress;
mod session;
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
    let home = super::home()?;
    if parsed.command == "watch" {
        // @sace-calls run
        return watch::run(&home, &global, parsed).await;
    }
    let tx_admin_action = tx_admin::parse_tx_admin_action(parsed)?;
    let key = session_key(global.session.as_deref(), |name| std::env::var(name).ok());
    let target = resolve_target(&home, &global).await?;
    if let Some(action) = tx_admin_action {
        // @sace-calls run
        return tx_admin::run(&home, &global, &target, &key, &action).await;
    }
    if parsed.command == "tx"
        && parsed
            .positional
            .first()
            .is_none_or(|action| action == "status")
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
    let export_branch = if parsed.command == "export-git" {
        parsed.value("branch")
    } else {
        None
    };
    if export_branch.is_some() && global.ref_name.is_some() {
        return Err(usage(
            "use either --branch or --ref with `sgp export-git`, not both",
        ));
    }
    let mut session = SgpSession::open(&home, target, &key)?;
    let has_tx = !global.no_tx && (global.tx.is_some() || session.state.tx_id.is_some());
    let plan = plan(parsed, has_tx, &read_stdin_input)?;
    let build = |state: &SessionState| -> Result<Value> {
        let tx = tx_block(&global, state, export_branch);
        Ok(match &plan {
            Plan::Steps(steps) => json!({"tx": tx, "steps": steps}),
            Plan::Raw(payload) => {
                let mut payload = payload.clone();
                if let Some(fields) = payload.as_object_mut() {
                    fields.entry("tx").or_insert(tx);
                }
                payload
            }
            Plan::TxStatus => json!({"tx": tx, "steps": []}),
        })
    };
    let allow_retry_without_tx = can_retry_after_tx_loss(parsed);
    let record_ref = export_branch.is_none();
    let (body, pipeline_ok) = session
        .call(
            &build,
            !global.no_tx,
            record_ref,
            allow_retry_without_tx,
            parsed.command,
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

mod replace;
