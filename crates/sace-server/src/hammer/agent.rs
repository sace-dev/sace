use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;

use super::config::{
    AGENT_PREFIX, DIFF_EVERY, HELPER_EVERY, HammerConfig, HammerMode, MAX_HELPERS_PER_AGENT,
    RESTART_CHECK_PACE, SHARED_SYMBOL, TEST_EVERY,
};
use super::mcp_client::{CallOpts, McpConn, ToolOutcome};
use super::metrics::{Lane, Recorder, SplitMix, push_capped};
use super::transport::{HammerError, Transport, short, truncate};

/// State shared by every virtual agent of one run.
pub(super) struct RunCtx {
    pub(super) cfg: Arc<HammerConfig>,
    pub(super) rec: Arc<Recorder>,
    pub(super) transport: Arc<Transport>,
    /// Symbol id of `<scratch-dir>/shared.py::hammer_shared` (the conflict target).
    pub(super) shared: Option<String>,
    pub(super) run_id: String,
    /// `None` = run until `max_iterations`.
    pub(super) deadline: Option<Instant>,
    pub(super) connect_gate: Semaphore,
}

/// One virtual agent: its own scratch file and function, its session and its dice.
pub(super) struct Agent {
    pub(super) ctx: Arc<RunCtx>,
    pub(super) idx: usize,
    /// `hammer_aNNNN`.
    pub(super) name: String,
    /// `<scratch-dir>/agent_NNNN.<ext>`.
    pub(super) path: String,
    /// Symbol id of `name` once it exists on the branch.
    pub(super) symbol_id: Option<String>,
    pub(super) conn: McpConn,
    pub(super) rng: SplitMix,
    pub(super) iteration: u64,
    pub(super) landed: u64,
    /// Mid-file helpers this agent created that landed.
    pub(super) helpers: u64,
}

impl Agent {
    fn new(ctx: Arc<RunCtx>, idx: usize) -> Self {
        let tokens = &ctx.cfg.tokens;
        let token = tokens
            .get(idx % tokens.len().max(1))
            .cloned()
            .unwrap_or_default();
        let conn = McpConn::new(Arc::clone(&ctx.transport), token);
        let salt = u64::try_from(idx).unwrap_or(u64::MAX).wrapping_add(1);
        let rng = SplitMix(ctx.cfg.seed ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let name = agent_symbol_name(idx);
        let path = format!(
            "{}/agent_{idx:04}.{}",
            ctx.cfg.scratch_dir,
            ctx.cfg.lang.extension()
        );
        Self {
            ctx,
            idx,
            name,
            path,
            symbol_id: None,
            conn,
            rng,
            iteration: 0,
            landed: 0,
            helpers: 0,
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the load harness's wall-clock run deadline, never replayed"
    )]
    fn done(&self) -> bool {
        self.ctx
            .cfg
            .max_iterations
            .is_some_and(|max| self.iteration >= max)
            || self
                .ctx
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Open the session (bounded concurrency) and find this agent's symbol on the branch.
    async fn start(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        {
            let _permit = ctx.connect_gate.acquire().await;
            self.conn.ensure_session(&ctx.rec).await?;
        }
        if ctx.cfg.mode.commits() {
            self.symbol_id = resolve_symbol(
                &mut self.conn,
                &ctx.rec,
                &ctx.cfg.branch,
                &self.path,
                &self.name,
            )
            .await?;
        }
        Ok(())
    }

    /// One iteration of the configured workload; failures are recorded, never fatal.
    async fn step(&mut self) {
        let ctx = Arc::clone(&self.ctx);
        let outcome = match ctx.cfg.mode {
            HammerMode::FastOnly => self.fast_ops().await,
            HammerMode::CommitStorm => {
                let conflict = self.rng.percent(ctx.cfg.conflict_pct);
                self.commit_cycle(conflict).await
            }
            HammerMode::PoisonCommits => self.poison_cycle().await,
            HammerMode::TestStorm => self.run_tests_op().await,
            HammerMode::Mixed => self.mixed_step().await,
            HammerMode::RestartCheck => {
                let outcome = self.restart_step().await;
                tokio::time::sleep(RESTART_CHECK_PACE).await;
                outcome
            }
        };
        if let Err(e) = outcome {
            ctx.rec.error(format!(
                "agent {} iteration {}: {e}",
                self.idx, self.iteration
            ));
        }
    }

    async fn mixed_step(&mut self) -> Result<(), HammerError> {
        let cfg = Arc::clone(&self.ctx.cfg);
        self.fast_ops().await?;
        if self.rng.percent(cfg.poison_pct) {
            self.poison_cycle().await?;
        } else {
            let conflict = self.rng.percent(cfg.conflict_pct);
            self.commit_cycle(conflict).await?;
        }
        if cfg.test_cmd.is_some() && self.iteration.is_multiple_of(TEST_EVERY) {
            self.run_tests_op().await?;
        }
        Ok(())
    }

    async fn restart_step(&mut self) -> Result<(), HammerError> {
        self.fast_ops().await?;
        self.commit_cycle(false).await
    }

    /// Fast AST lane: `list_containers`, `search_symbols`, `read_symbol`, `read_symbols` and
    /// `grep_graph` on the branch.
    async fn fast_ops(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let (rec, branch) = (&ctx.rec, ctx.cfg.branch.as_str());
        let plain = CallOpts::default();
        let list = json!({ "ref": branch, "prefix": ctx.cfg.scratch_dir });
        self.conn
            .call(rec, Lane::FastAst, "list_containers", &list, plain)
            .await?;
        let query = if self.symbol_id.is_some() {
            self.name.as_str()
        } else {
            SHARED_SYMBOL
        };
        let search = json!({ "query": query, "ref": branch, "path_prefix": ctx.cfg.scratch_dir, "limit": 10 });
        self.conn
            .call(rec, Lane::FastAst, "search_symbols", &search, plain)
            .await?;
        let mut ops = 3;
        if let Some(id) = self.symbol_id.as_ref().or(ctx.shared.as_ref()) {
            let read = json!({ "symbol_id": id, "ref": branch });
            self.conn
                .call(rec, Lane::FastAst, "read_symbol", &read, plain)
                .await?;
            ops += 1;
        }
        let ids: Vec<&String> = self.symbol_id.iter().chain(ctx.shared.iter()).collect();
        if !ids.is_empty() {
            let read = json!({ "symbol_ids": ids, "ref": branch });
            self.conn
                .call(rec, Lane::FastAst, "read_symbols", &read, plain)
                .await?;
            ops += 1;
        }
        let grep = json!({ "pattern": SHARED_SYMBOL, "ref": branch, "limit": 10 });
        self.conn
            .call(rec, Lane::FastAst, "grep_graph", &grep, plain)
            .await?;
        Recorder::add(&rec.c.fast_ops, ops);
        Ok(())
    }

    /// `begin_tx` on the branch, registering the tx with the aliasing detector.
    async fn begin(&mut self) -> Result<u64, HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        let args = json!({ "ref": ctx.cfg.branch });
        let out = self
            .conn
            .call(rec, Lane::Compile, "begin_tx", &args, CallOpts::default())
            .await?;
        let tx = out
            .result()
            .get("tx_id")
            .and_then(Value::as_u64)
            .filter(|_| out.ok)
            .ok_or_else(|| {
                HammerError::Protocol(format!("begin_tx failed: {}", short(&out.envelope)))
            })?;
        if let Some(other) = rec.claim_tx(tx, self.idx) {
            rec.violation(
                &rec.c.tx_aliasing_violations,
                format!(
                    "begin_tx handed tx {tx} to agent {} while agent {other} still holds it",
                    self.idx
                ),
            );
        }
        Ok(tx)
    }

    /// Abort `tx` when still `open` and release it from the aliasing detector.
    async fn finish_tx(&mut self, tx: u64, open: bool) {
        let ctx = Arc::clone(&self.ctx);
        if open {
            let args = json!({ "tx_id": tx });
            let _aborted = self
                .conn
                .call(&ctx.rec, Lane::Compile, "abort", &args, CallOpts::default())
                .await;
        }
        ctx.rec.release_tx(tx, self.idx);
    }

    /// Aliasing check: no other agent's symbol may appear in a view of this agent's tx.
    fn check_foreign(&self, view: &Value, tool: &str, tx: u64) {
        if let Some(other) = foreign_agent(&view.to_string(), self.idx) {
            let rec = &self.ctx.rec;
            rec.violation(
                &rec.c.tx_aliasing_violations,
                format!(
                    "{tool} of agent {}'s tx {tx} shows agent {other}'s symbol",
                    self.idx
                ),
            );
        }
    }

    fn check_preview(&self, tx: u64, preview: &ToolOutcome) {
        if let Some(reported) = preview.result().get("tx_id").and_then(Value::as_u64)
            && reported != tx
        {
            let rec = &self.ctx.rec;
            rec.violation(
                &rec.c.tx_aliasing_violations,
                format!(
                    "preview_tx of agent {}'s tx {tx} described tx {reported}",
                    self.idx
                ),
            );
        }
        self.check_foreign(&preview.envelope, "preview_tx", tx);
    }

    fn idempotency_key(&self, kind: &str) -> String {
        format!(
            "hammer-{}-{kind}-a{}-i{}",
            self.ctx.run_id, self.idx, self.iteration
        )
    }

    /// `commit` under `key`: `(ok, envelope)`; an HTTP refusal is a failed commit, not an error.
    async fn commit(
        &mut self,
        args: &Value,
        key: &str,
        stream: bool,
    ) -> Result<(bool, Value), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let opts = CallOpts {
            idempotency_key: Some(key),
            stream,
        };
        match self
            .conn
            .call(&ctx.rec, Lane::Commit, "commit", args, opts)
            .await
        {
            Ok(out) => Ok((out.ok, out.envelope)),
            Err(HammerError::Http { status, body, .. }) => Ok((
                false,
                json!({ "ok": false, "http_status": status, "error": body }),
            )),
            Err(e) => Err(e),
        }
    }

    /// A valid edit (plus the shared symbol when `conflict`) staged, previewed and committed.
    async fn commit_cycle(&mut self, conflict: bool) -> Result<(), HammerError> {
        let tx = self.begin().await?;
        let landed = self.commit_in_tx(tx, conflict).await;
        self.finish_tx(tx, !matches!(landed, Ok(true))).await;
        landed.map(|_| ())
    }

    async fn commit_in_tx(&mut self, tx: u64, conflict: bool) -> Result<bool, HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        let lang = ctx.cfg.lang;
        let value = self.iteration.wrapping_add(1);
        let body = lang.function(&self.name, value, "");
        let mut lines = line_count(&body);
        let creating = self.symbol_id.is_none();
        let mut helper = None;
        let mut ops = Vec::new();
        if let Some(id) = &self.symbol_id {
            ops.push(json!({ "op": "write_symbol", "symbol_id": id, "body": body }));
            if self.iteration % HELPER_EVERY == 1 && self.helpers < MAX_HELPERS_PER_AGENT {
                let name = helper_name(&self.name, &ctx.run_id, self.iteration);
                let helper_body = lang.function(&name, value, "");
                lines += line_count(&helper_body);
                // Placed right after the agent's function, so above its `_tail`: mid-file.
                ops.push(json!({ "op": "create_symbol", "path": self.path, "after_symbol_id": id, "body": helper_body }));
                helper = Some(name);
            }
        } else {
            let tail = lang.function(&format!("{}_tail", self.name), 0, "");
            lines += line_count(&tail);
            ops.push(
                json!({ "op": "create_container", "path": self.path, "language": lang.as_str() }),
            );
            ops.push(json!({ "op": "create_symbol", "path": self.path, "body": body }));
            ops.push(json!({ "op": "create_symbol", "path": self.path, "body": tail }));
        }
        if conflict && let Some(shared) = &ctx.shared {
            let shared_body = lang.function(
                SHARED_SYMBOL,
                value,
                &format!("last writer: agent {}", self.idx),
            );
            lines += line_count(&shared_body);
            ops.push(json!({ "op": "write_symbol", "symbol_id": shared, "body": shared_body }));
        }
        let plain = CallOpts::default();
        let stage = json!({ "tx_id": tx, "ops": ops });
        let staged = self
            .conn
            .call(rec, Lane::Compile, "stage_batch", &stage, plain)
            .await?;
        if !staged.ok {
            Recorder::bump(&rec.c.stage_rejected);
            rec.error(format!(
                "agent {}: valid stage_batch refused: {}",
                self.idx,
                short(&staged.envelope)
            ));
            if creating {
                // Another run (or a lost reply) may have created the file already.
                self.symbol_id =
                    resolve_symbol(&mut self.conn, rec, &ctx.cfg.branch, &self.path, &self.name)
                        .await?;
            }
            return Ok(false);
        }
        let tx_args = json!({ "tx_id": tx });
        let preview = self
            .conn
            .call(rec, Lane::Compile, "preview_tx", &tx_args, plain)
            .await?;
        self.check_preview(tx, &preview);
        if self.iteration.is_multiple_of(DIFF_EVERY) {
            let diff = self
                .conn
                .call(rec, Lane::Compile, "diff_tx", &tx_args, plain)
                .await?;
            self.check_foreign(&diff.envelope, "diff_tx", tx);
        }
        let message = format!(
            "sace-hammer {}: agent {} iteration {}",
            ctx.run_id, self.idx, self.iteration
        );
        let args = json!({ "tx_id": tx, "message": message });
        let key = self.idempotency_key("c");
        let stream = self.iteration.is_multiple_of(2);
        Recorder::bump(&rec.c.commits_attempted);
        rec.expect_pending(self.idx, &self.path, &self.name, value);
        let (ok, envelope) = self.commit(&args, &key, stream).await?;
        if ok {
            self.settle(value, true, helper.as_deref());
            self.on_landed(lines, creating, &args, &key, &envelope)
                .await?;
            return Ok(true);
        }
        if !is_conflict(&envelope) {
            self.settle(value, false, None);
            Recorder::bump(&rec.c.commits_rejected);
            rec.error(format!(
                "agent {}: valid commit refused: {}",
                self.idx,
                short(&envelope)
            ));
            return Ok(false);
        }
        Recorder::bump(&rec.c.conflicts);
        let rebased = self
            .conn
            .call(rec, Lane::Compile, "rebase_tx", &tx_args, plain)
            .await?;
        if !rebased.ok {
            self.settle(value, false, None);
            Recorder::bump(&rec.c.commits_rejected);
            return Ok(false);
        }
        let retry_key = self.idempotency_key("r");
        let (ok, envelope) = self.commit(&args, &retry_key, false).await?;
        if ok {
            Recorder::bump(&rec.c.conflicts_recovered);
            self.settle(value, true, helper.as_deref());
            self.on_landed(lines, creating, &args, &retry_key, &envelope)
                .await?;
            return Ok(true);
        }
        self.settle(value, false, None);
        Recorder::bump(&rec.c.commits_rejected);
        Ok(false)
    }

    /// Settle this agent's pending write of `value` for the read-back invariant: it `landed`
    /// (with its optional mid-file `helper`) or was refused.
    fn settle(&mut self, value: u64, landed: bool, helper: Option<&str>) {
        let rec = &self.ctx.rec;
        if landed && helper.is_some() {
            self.helpers += 1;
            Recorder::bump(&rec.c.helpers_created);
        }
        rec.expect_settled(self.idx, value, landed, helper);
    }

    /// Bookkeeping of a landed valid commit, plus the periodic idempotent replay.
    async fn on_landed(
        &mut self,
        lines: u64,
        created: bool,
        args: &Value,
        key: &str,
        envelope: &Value,
    ) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        Recorder::bump(&rec.c.commits_landed);
        Recorder::add(&rec.c.lines_committed, lines);
        self.landed += 1;
        let original = envelope
            .pointer("/result/commit_id")
            .cloned()
            .unwrap_or(Value::Null);
        if ctx.cfg.replay_every > 0 && self.landed.is_multiple_of(ctx.cfg.replay_every) {
            self.replay(args, key, &original).await;
        }
        if created {
            self.symbol_id =
                resolve_symbol(&mut self.conn, rec, &ctx.cfg.branch, &self.path, &self.name)
                    .await?;
        }
        Ok(())
    }

    /// Re-send a landed `commit` with its `Idempotency-Key`: it must replay the recorded reply,
    /// never commit again.
    async fn replay(&mut self, args: &Value, key: &str, original: &Value) {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        Recorder::bump(&rec.c.idempotency_replays);
        let opts = CallOpts {
            idempotency_key: Some(key),
            stream: false,
        };
        match self
            .conn
            .call(rec, Lane::Compile, "commit", args, opts)
            .await
        {
            Ok(out) if out.ok => {
                let replayed = out
                    .result()
                    .get("commit_id")
                    .cloned()
                    .unwrap_or(Value::Null);
                if replayed != *original {
                    rec.violation(
                        &rec.c.idempotency_violations,
                        format!(
                            "agent {}: replaying Idempotency-Key {key} committed again ({replayed} != original {original})",
                            self.idx
                        ),
                    );
                }
            }
            Ok(_) | Err(_) => Recorder::bump(&rec.c.idempotency_replay_errors),
        }
    }

    /// A deliberately broken edit of this agent's symbol (or the shared one): it must never land.
    async fn poison_cycle(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let target = match (&self.symbol_id, &ctx.shared) {
            (Some(own), _) => (own.clone(), self.name.clone()),
            (None, Some(shared)) => (shared.clone(), SHARED_SYMBOL.to_string()),
            (None, None) => return self.commit_cycle(false).await,
        };
        Recorder::bump(&ctx.rec.c.poison_attempts);
        let tx = self.begin().await?;
        let landed = self.poison_in_tx(tx, &target.0, &target.1).await;
        self.finish_tx(tx, !matches!(landed, Ok(true))).await;
        landed.map(|_| ())
    }

    async fn poison_in_tx(
        &mut self,
        tx: u64,
        target: &str,
        name: &str,
    ) -> Result<bool, HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        let plain = CallOpts::default();
        let body = ctx.cfg.lang.poison(name, self.rng.next_u64());
        let stage = json!({ "tx_id": tx, "ops": [{ "op": "write_symbol", "symbol_id": target, "body": body }] });
        match self
            .conn
            .call(rec, Lane::Compile, "stage_batch", &stage, plain)
            .await
        {
            Ok(out) if out.ok => {}
            Ok(_) | Err(HammerError::Http { .. }) => {
                Recorder::bump(&rec.c.poison_rejected);
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
        self.conn
            .call(
                rec,
                Lane::Compile,
                "preview_tx",
                &json!({ "tx_id": tx }),
                plain,
            )
            .await?;
        let message = format!(
            "sace-hammer {}: POISON agent {} iteration {}",
            ctx.run_id, self.idx, self.iteration
        );
        let args = json!({ "tx_id": tx, "message": message });
        let key = self.idempotency_key("p");
        let (ok, envelope) = self.commit(&args, &key, false).await?;
        if ok {
            rec.violation(
                &rec.c.poison_commit_accepted,
                format!(
                    "agent {}: broken body of `{name}` was committed: {}",
                    self.idx,
                    short(&envelope)
                ),
            );
            return Ok(true);
        }
        Recorder::bump(&rec.c.poison_rejected);
        Ok(false)
    }

    /// `run_tests` of `--test-cmd` on the branch (delta projection, streamed).
    async fn run_tests_op(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let Some((command, args)) = ctx.cfg.test_cmd.as_ref().and_then(|cmd| cmd.split_first())
        else {
            return Ok(());
        };
        let rec = &ctx.rec;
        let run = json!({ "command": command, "args": args, "ref": ctx.cfg.branch, "projection": "delta" });
        let opts = CallOpts {
            idempotency_key: None,
            stream: true,
        };
        let out = self
            .conn
            .call(rec, Lane::Test, "run_tests", &run, opts)
            .await?;
        Recorder::bump(&rec.c.tests_run);
        let passed = out.ok
            && out
                .result()
                .get("passed")
                .and_then(Value::as_bool)
                .unwrap_or(true);
        if !passed {
            Recorder::bump(&rec.c.tests_failed);
        }
        Ok(())
    }
}

/// Drive one virtual agent until its iterations or the run deadline are exhausted.
pub(super) async fn run_agent(ctx: Arc<RunCtx>, idx: usize) {
    let mut agent = Agent::new(Arc::clone(&ctx), idx);
    if let Err(e) = agent.start().await {
        Recorder::bump(&ctx.rec.c.agents_failed);
        push_capped(&ctx.rec.errors, format!("agent {idx} failed to start: {e}"));
        return;
    }
    while !agent.done() {
        agent.step().await;
        agent.iteration += 1;
    }
    agent.conn.close(&ctx.rec).await;
}

/// `name -> symbol_id` of every member of container `path` on `branch` (`None` when the
/// container is missing or unreadable).
pub(super) async fn container_outline(
    conn: &mut McpConn,
    rec: &Recorder,
    lane: Lane,
    branch: &str,
    path: &str,
) -> Result<Option<BTreeMap<String, String>>, HammerError> {
    let args = json!({ "path": path, "ref": branch });
    let out = match conn
        .call(rec, lane, "read_container", &args, CallOpts::default())
        .await
    {
        Ok(out) if out.ok => out,
        Ok(_) | Err(HammerError::Http { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    let members = out
        .result()
        .get("outline")
        .and_then(Value::as_array)
        .map(|outline| {
            outline
                .iter()
                .filter_map(|member| {
                    let name = member.get("name").and_then(Value::as_str)?;
                    let id = member.get("symbol_id").and_then(Value::as_str)?;
                    Some((name.to_string(), id.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Some(members))
}

/// The live symbol id of `name` in container `path` on `branch` (`None` when either is missing).
pub(super) async fn resolve_symbol(
    conn: &mut McpConn,
    rec: &Recorder,
    branch: &str,
    path: &str,
    name: &str,
) -> Result<Option<String>, HammerError> {
    let outline = container_outline(conn, rec, Lane::FastAst, branch, path).await?;
    Ok(outline.and_then(|mut members| members.remove(name)))
}

/// Prepare the run: optionally fork the scratch branch, then find (or seed) the shared symbol.
pub(super) async fn setup(
    cfg: &HammerConfig,
    transport: &Arc<Transport>,
    rec: &Recorder,
) -> Result<Option<String>, HammerError> {
    let token = cfg
        .tokens
        .first()
        .cloned()
        .ok_or_else(|| HammerError::Protocol("no bearer token".to_string()))?;
    let mut conn = McpConn::new(Arc::clone(transport), token);
    conn.ensure_session(rec).await?;
    let shared = setup_with(&mut conn, cfg, rec).await;
    conn.close(rec).await;
    shared
}

pub(super) async fn setup_with(
    conn: &mut McpConn,
    cfg: &HammerConfig,
    rec: &Recorder,
) -> Result<Option<String>, HammerError> {
    let plain = CallOpts::default();
    if cfg.create_branch {
        create_branch(conn, cfg, rec).await?;
    }
    let shared_path = format!("{}/shared.{}", cfg.scratch_dir, cfg.lang.extension());
    if let Some(id) = resolve_symbol(conn, rec, &cfg.branch, &shared_path, SHARED_SYMBOL).await? {
        return Ok(Some(id));
    }
    if !cfg.mode.commits() {
        return Ok(None);
    }
    let begun = conn
        .call(
            rec,
            Lane::Compile,
            "begin_tx",
            &json!({ "ref": cfg.branch }),
            plain,
        )
        .await?;
    let tx = begun
        .result()
        .get("tx_id")
        .and_then(Value::as_u64)
        .filter(|_| begun.ok)
        .ok_or_else(|| {
            HammerError::Protocol(format!("setup begin_tx failed: {}", short(&begun.envelope)))
        })?;
    let seed = cfg.lang.function(SHARED_SYMBOL, 0, "last writer: agent 0");
    let ops = json!([
        { "op": "create_container", "path": shared_path, "language": cfg.lang.as_str() },
        { "op": "create_symbol", "path": shared_path, "body": seed },
    ]);
    let staged = conn
        .call(
            rec,
            Lane::Compile,
            "stage_batch",
            &json!({ "tx_id": tx, "ops": ops }),
            plain,
        )
        .await?;
    let committed = if staged.ok {
        let commit =
            json!({ "tx_id": tx, "message": "sace-hammer: seed the shared conflict symbol" });
        conn.call(rec, Lane::Commit, "commit", &commit, plain)
            .await?
    } else {
        staged
    };
    if !committed.ok {
        let _aborted = conn
            .call(rec, Lane::Compile, "abort", &json!({ "tx_id": tx }), plain)
            .await;
        return Err(HammerError::Protocol(format!(
            "seeding {shared_path} failed: {}",
            short(&committed.envelope)
        )));
    }
    resolve_symbol(conn, rec, &cfg.branch, &shared_path, SHARED_SYMBOL).await
}

/// Fork `cfg.branch` from `cfg.base_ref`; an already existing branch is reused.
pub(super) async fn create_branch(
    conn: &mut McpConn,
    cfg: &HammerConfig,
    rec: &Recorder,
) -> Result<(), HammerError> {
    let args = json!({ "name": cfg.branch, "from_ref": cfg.base_ref });
    let refusal = match conn
        .call(
            rec,
            Lane::FastAst,
            "create_branch",
            &args,
            CallOpts::default(),
        )
        .await
    {
        Ok(out) if out.ok => return Ok(()),
        Ok(out) => out.envelope.to_string(),
        Err(HammerError::Http { body, .. }) => body,
        Err(e) => return Err(e),
    };
    if refusal.to_ascii_lowercase().contains("exist") {
        return Ok(());
    }
    Err(HammerError::Protocol(format!(
        "create_branch `{}` from `{}` failed: {}",
        cfg.branch,
        cfg.base_ref,
        truncate(&refusal, 400)
    )))
}

/// `hammer_aNNNN`: agent `idx`'s function name.
pub(super) fn agent_symbol_name(idx: usize) -> String {
    format!("{AGENT_PREFIX}{idx:04}")
}

/// `<agent>_r<run>_i<iteration>`: a mid-file helper name unique across runs and iterations.
pub(super) fn helper_name(agent: &str, run_id: &str, iteration: u64) -> String {
    let run: String = run_id.chars().take(8).collect();
    format!("{agent}_r{run}_i{iteration}")
}

pub(super) fn line_count(body: &str) -> u64 {
    u64::try_from(body.lines().count()).unwrap_or(u64::MAX)
}

/// The first agent other than `own` whose `hammer_aNNNN` symbol name appears in `text`.
pub(super) fn foreign_agent(text: &str, own: usize) -> Option<usize> {
    let mut rest = text;
    while let Some(at) = rest.find(AGENT_PREFIX) {
        let after = rest.get(at + AGENT_PREFIX.len()..)?;
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if digits.len() >= 4
            && let Ok(agent) = digits.parse::<usize>()
            && agent != own
        {
            return Some(agent);
        }
        rest = after;
    }
    None
}

/// Whether a refused commit was a concurrency conflict (`rebase_tx` and retry).
pub(super) fn is_conflict(envelope: &Value) -> bool {
    let text = envelope.to_string().to_ascii_lowercase();
    text.contains("conflict") || text.contains("rebase") || text.contains("stale")
}

/// A per-run id making every `Idempotency-Key` unique across runs.
#[expect(
    clippy::disallowed_methods,
    reason = "a client-side load harness salts its run id with the wall clock, never replayed"
)]
pub(super) fn new_run_id(seed: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mixed = now.as_secs().rotate_left(20)
        ^ u64::from(now.subsec_nanos())
        ^ u64::from(std::process::id()).rotate_left(40)
        ^ seed;
    format!("{mixed:x}")
}
