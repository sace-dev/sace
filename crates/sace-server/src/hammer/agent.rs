use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Semaphore;

use super::config::{
    AGENT_PREFIX, DIFF_EVERY, HELPER_EVERY, HammerConfig, HammerMode, MAX_HELPERS_PER_AGENT,
    RESTART_CHECK_PACE, SHARED_SYMBOL, TEST_EVERY,
};
use super::metrics::{Lane, Recorder, SplitMix, push_capped};
use super::sgp_client::{CallOpts, SgpConn, SgpOutcome};
use super::transport::{HammerError, Transport, short, truncate};

/// State shared by every virtual agent of one run.
pub(super) struct RunCtx {
    pub(super) cfg: Arc<HammerConfig>,
    pub(super) rec: Arc<Recorder>,
    pub(super) transport: Arc<Transport>,
    /// Symbol id of `<scratch-dir>/shared.<ext>::hammer_shared` (the conflict target).
    pub(super) shared: Option<String>,
    pub(super) run_id: String,
    /// `None` = run until `max_iterations`.
    pub(super) deadline: Option<Instant>,
    pub(super) connect_gate: Semaphore,
}

/// One virtual agent: its own scratch file and function, its SGP session and its dice.
pub(super) struct Agent {
    pub(super) ctx: Arc<RunCtx>,
    pub(super) idx: usize,
    /// `hammer_aNNNN`.
    pub(super) name: String,
    /// `<scratch-dir>/agent_NNNN.<ext>`.
    pub(super) path: String,
    /// Symbol id of `name` once it exists on the branch.
    pub(super) symbol_id: Option<String>,
    pub(super) conn: SgpConn,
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
        let session_id = format!("hammer-{}-a{idx:04}", ctx.run_id);
        let conn = SgpConn::new(Arc::clone(&ctx.transport), token, session_id);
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

    /// Open the initial HTTP connection (bounded concurrency) and find this agent's symbol on
    /// the branch.
    async fn start(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        {
            let _permit = ctx.connect_gate.acquire().await;
            self.conn.connect().await?;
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

    /// Fast AST lane: `list`, `search`, single `read`, batch `read` and `grep` on the branch.
    async fn fast_ops(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let (rec, branch) = (&ctx.rec, ctx.cfg.branch.as_str());
        let plain = CallOpts::default();
        let list = json!({
            "tx": { "ref": branch },
            "steps": [{ "op": "list", "prefix": ctx.cfg.scratch_dir }],
        });
        self.conn
            .call(rec, Lane::FastAst, "list", &list, plain)
            .await?;
        let query = if self.symbol_id.is_some() {
            self.name.as_str()
        } else {
            SHARED_SYMBOL
        };
        let search = json!({
            "tx": { "ref": branch },
            "steps": [{
                "op": "search",
                "query": query,
                "path_prefix": ctx.cfg.scratch_dir,
                "limit": 10,
            }],
        });
        self.conn
            .call(rec, Lane::FastAst, "search", &search, plain)
            .await?;
        let mut ops = 3;
        if let Some(id) = self.symbol_id.as_ref().or(ctx.shared.as_ref()) {
            let read = json!({
                "tx": { "ref": branch },
                "steps": [{ "op": "read", "target": id }],
            });
            self.conn
                .call(rec, Lane::FastAst, "read", &read, plain)
                .await?;
            ops += 1;
        }
        let ids: Vec<&String> = self.symbol_id.iter().chain(ctx.shared.iter()).collect();
        if !ids.is_empty() {
            let read = json!({
                "tx": { "ref": branch },
                "steps": [{ "op": "read", "targets": ids }],
            });
            self.conn
                .call(rec, Lane::FastAst, "read_batch", &read, plain)
                .await?;
            ops += 1;
        }
        let grep = json!({
            "tx": { "ref": branch },
            "steps": [{ "op": "grep", "pattern": SHARED_SYMBOL, "limit": 10 }],
        });
        self.conn
            .call(rec, Lane::FastAst, "grep", &grep, plain)
            .await?;
        Recorder::add(&rec.c.fast_ops, ops);
        Ok(())
    }

    /// Register `tx` with the aliasing detector.
    fn claim_tx(&self, tx: u64) {
        let rec = &self.ctx.rec;
        if let Some(other) = rec.claim_tx(tx, self.idx) {
            rec.violation(
                &rec.c.tx_aliasing_violations,
                format!(
                    "SGP handed tx {tx} to agent {} while agent {other} still holds it",
                    self.idx
                ),
            );
        }
    }

    /// Abort `tx` when still `open` and release it from the aliasing detector.
    async fn finish_tx(&mut self, tx: u64, open: bool) {
        let ctx = Arc::clone(&self.ctx);
        if open {
            let req = json!({
                "tx": {
                    "tx_id": tx,
                    "ref": ctx.cfg.branch,
                    "auto_abort_on_error": false,
                },
                "steps": [{ "op": "abort" }],
            });
            let _aborted = self
                .conn
                .call(&ctx.rec, Lane::Compile, "abort", &req, CallOpts::default())
                .await;
        }
        ctx.rec.release_tx(tx, self.idx);
    }

    /// Aliasing check: no other agent's symbol may appear in a view of this agent's tx.
    fn check_foreign(&self, view: &Value, op: &str, tx: u64) {
        if let Some(other) = foreign_agent(&view.to_string(), self.idx) {
            let rec = &self.ctx.rec;
            rec.violation(
                &rec.c.tx_aliasing_violations,
                format!(
                    "{op} of agent {}'s tx {tx} shows agent {other}'s symbol",
                    self.idx
                ),
            );
        }
    }

    fn check_preview(&self, tx: u64, preview: &SgpOutcome) {
        let step = preview.step_result(0);
        if let Some(reported) = step.get("tx_id").and_then(Value::as_u64)
            && reported != tx
        {
            let rec = &self.ctx.rec;
            rec.violation(
                &rec.c.tx_aliasing_violations,
                format!(
                    "preview of agent {}'s tx {tx} described tx {reported}",
                    self.idx
                ),
            );
        }
        self.check_foreign(step, "preview", tx);
    }

    fn idempotency_key(&self, kind: &str) -> String {
        format!(
            "hammer-{}-{kind}-a{}-i{}",
            self.ctx.run_id, self.idx, self.iteration
        )
    }

    /// `commit` under `key`: `(ok, envelope)`; an HTTP refusal is a failed commit, not an error.
    async fn commit(&mut self, pipeline: &Value, key: &str) -> Result<(bool, Value), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let opts = CallOpts {
            idempotency_key: Some(key),
        };
        match self
            .conn
            .call(&ctx.rec, Lane::Commit, "commit", pipeline, opts)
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
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        let lang = ctx.cfg.lang;
        let value = self.iteration.wrapping_add(1);
        let body = lang.function(&self.name, value, "");
        let mut lines = line_count(&body);
        let creating = self.symbol_id.is_none();
        let mut helper = None;
        let mut steps = Vec::new();
        if let Some(id) = &self.symbol_id {
            steps.push(json!({ "op": "edit", "symbol_id": id, "body": body }));
            if self.iteration % HELPER_EVERY == 1 && self.helpers < MAX_HELPERS_PER_AGENT {
                let name = helper_name(&self.name, &ctx.run_id, self.iteration);
                let helper_body = lang.function(&name, value, "");
                lines += line_count(&helper_body);
                // Placed right after the agent's function, so above its `_tail`: mid-file.
                steps.push(json!({
                    "op": "create",
                    "scope": "symbol",
                    "path": self.path,
                    "after_symbol_id": id,
                    "body": helper_body,
                }));
                helper = Some(name);
            }
        } else {
            let tail = lang.function(&format!("{}_tail", self.name), 0, "");
            lines += line_count(&tail);
            steps.push(json!({
                "op": "create",
                "scope": "container",
                "path": self.path,
                "language": lang.as_str(),
            }));
            steps.push(json!({
                "op": "create",
                "scope": "symbol",
                "path": self.path,
                "body": body,
            }));
            steps.push(json!({
                "op": "create",
                "scope": "symbol",
                "path": self.path,
                "body": tail,
            }));
        }
        if conflict && let Some(shared) = &ctx.shared {
            let shared_body = lang.function(
                SHARED_SYMBOL,
                value,
                &format!("last writer: agent {}", self.idx),
            );
            lines += line_count(&shared_body);
            steps.push(json!({ "op": "edit", "symbol_id": shared, "body": shared_body }));
        }
        let stage_req = json!({
            "tx": {
                "ref": ctx.cfg.branch,
                "auto_rebase": false,
                "auto_abort_on_error": true,
            },
            "steps": steps,
        });
        let staged = self
            .conn
            .call(rec, Lane::Compile, "stage", &stage_req, CallOpts::default())
            .await?;
        if !staged.ok {
            if staged.tx_alive()
                && let Some(tx) = staged.tx_id()
            {
                self.claim_tx(tx);
                self.finish_tx(tx, true).await;
            }
            Recorder::bump(&rec.c.stage_rejected);
            rec.error(format!(
                "agent {}: valid stage refused: {}",
                self.idx,
                short(&staged.envelope)
            ));
            if creating {
                // Another run (or a lost reply) may have created the file already.
                self.symbol_id =
                    resolve_symbol(&mut self.conn, rec, &ctx.cfg.branch, &self.path, &self.name)
                        .await?;
            }
            return Ok(());
        }
        let tx = staged.tx_id().ok_or_else(|| {
            HammerError::Protocol(format!(
                "stage returned no tx_id: {}",
                short(&staged.envelope)
            ))
        })?;
        self.claim_tx(tx);
        let landed = self
            .commit_staged_tx(tx, creating, value, lines, helper.as_deref())
            .await;
        self.finish_tx(tx, !matches!(landed, Ok(true))).await;
        landed.map(|_| ())
    }

    async fn commit_staged_tx(
        &mut self,
        tx: u64,
        creating: bool,
        value: u64,
        lines: u64,
        helper: Option<&str>,
    ) -> Result<bool, HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        let branch = ctx.cfg.branch.as_str();
        let plain = CallOpts::default();
        let preview_req = json!({
            "tx": { "tx_id": tx, "ref": branch, "auto_abort_on_error": false },
            "steps": [{ "op": "preview" }],
        });
        let preview = self
            .conn
            .call(rec, Lane::Compile, "preview", &preview_req, plain)
            .await?;
        self.check_preview(tx, &preview);
        if self.iteration.is_multiple_of(DIFF_EVERY) {
            let diff_req = json!({
                "tx": { "tx_id": tx, "ref": branch, "auto_abort_on_error": false },
                "steps": [{ "op": "diff" }],
            });
            let diff = self
                .conn
                .call(rec, Lane::Compile, "diff", &diff_req, plain)
                .await?;
            self.check_foreign(diff.step_result(0), "diff", tx);
        }
        let message = format!(
            "sace-hammer {}: agent {} iteration {}",
            ctx.run_id, self.idx, self.iteration
        );
        let commit_req = json!({
            "tx": {
                "tx_id": tx,
                "ref": branch,
                "auto_rebase": false,
                "auto_abort_on_error": false,
            },
            "steps": [{ "op": "commit", "message": message }],
        });
        let key = self.idempotency_key("c");
        Recorder::bump(&rec.c.commits_attempted);
        rec.expect_pending(self.idx, &self.path, &self.name, value);
        let (ok, envelope) = self.commit(&commit_req, &key).await?;
        if ok {
            self.settle(value, true, helper);
            self.on_landed(lines, creating, &commit_req, &key, &envelope)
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
        let rebase_req = json!({
            "tx": { "tx_id": tx, "ref": branch, "auto_abort_on_error": false },
            "steps": [{ "op": "rebase" }],
        });
        let rebased = self
            .conn
            .call(rec, Lane::Compile, "rebase", &rebase_req, plain)
            .await?;
        if !rebased.ok {
            self.settle(value, false, None);
            Recorder::bump(&rec.c.commits_rejected);
            return Ok(false);
        }
        let retry_key = self.idempotency_key("r");
        let (ok, envelope) = self.commit(&commit_req, &retry_key).await?;
        if ok {
            Recorder::bump(&rec.c.conflicts_recovered);
            self.settle(value, true, helper);
            self.on_landed(lines, creating, &commit_req, &retry_key, &envelope)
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
        commit_req: &Value,
        key: &str,
        envelope: &Value,
    ) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        Recorder::bump(&rec.c.commits_landed);
        Recorder::add(&rec.c.lines_committed, lines);
        self.landed += 1;
        let original = envelope
            .pointer("/result/steps/0/result/commit_id")
            .cloned()
            .unwrap_or(Value::Null);
        if ctx.cfg.replay_every > 0 && self.landed.is_multiple_of(ctx.cfg.replay_every) {
            self.replay(commit_req, key, &original).await;
        }
        if created {
            self.symbol_id =
                resolve_symbol(&mut self.conn, rec, &ctx.cfg.branch, &self.path, &self.name)
                    .await?;
        }
        Ok(())
    }

    /// Re-send a landed `commit` pipeline with its `Idempotency-Key`: it must replay the
    /// recorded reply, never commit again.
    async fn replay(&mut self, commit_req: &Value, key: &str, original: &Value) {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        Recorder::bump(&rec.c.idempotency_replays);
        let opts = CallOpts {
            idempotency_key: Some(key),
        };
        match self
            .conn
            .call(rec, Lane::Compile, "commit_replay", commit_req, opts)
            .await
        {
            Ok(out) if out.ok => {
                let replayed = out
                    .step_result(0)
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
        let rec = &ctx.rec;
        let target = match (&self.symbol_id, &ctx.shared) {
            (Some(own), _) => (own.clone(), self.name.clone()),
            (None, Some(shared)) => (shared.clone(), SHARED_SYMBOL.to_string()),
            (None, None) => return self.commit_cycle(false).await,
        };
        Recorder::bump(&rec.c.poison_attempts);
        let body = ctx.cfg.lang.poison(&target.1, self.rng.next_u64());
        let stage_req = json!({
            "tx": {
                "ref": ctx.cfg.branch,
                "auto_rebase": false,
                "auto_abort_on_error": true,
            },
            "steps": [{ "op": "edit", "symbol_id": target.0, "body": body }],
        });
        let staged = match self
            .conn
            .call(
                rec,
                Lane::Compile,
                "poison_stage",
                &stage_req,
                CallOpts::default(),
            )
            .await
        {
            Ok(out) if out.ok => out,
            Ok(out) => {
                if out.tx_alive()
                    && let Some(tx) = out.tx_id()
                {
                    self.claim_tx(tx);
                    self.finish_tx(tx, true).await;
                }
                Recorder::bump(&rec.c.poison_rejected);
                return Ok(());
            }
            Err(HammerError::Http { .. }) => {
                Recorder::bump(&rec.c.poison_rejected);
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let tx = staged.tx_id().ok_or_else(|| {
            HammerError::Protocol(format!(
                "poison stage returned no tx_id: {}",
                short(&staged.envelope)
            ))
        })?;
        self.claim_tx(tx);
        let landed = self.poison_staged_tx(tx, &target.1).await;
        self.finish_tx(tx, !matches!(landed, Ok(true))).await;
        landed.map(|_| ())
    }

    async fn poison_staged_tx(&mut self, tx: u64, name: &str) -> Result<bool, HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let rec = &ctx.rec;
        let branch = ctx.cfg.branch.as_str();
        let preview_req = json!({
            "tx": { "tx_id": tx, "ref": branch, "auto_abort_on_error": false },
            "steps": [{ "op": "preview" }],
        });
        self.conn
            .call(
                rec,
                Lane::Compile,
                "poison_preview",
                &preview_req,
                CallOpts::default(),
            )
            .await?;
        let message = format!(
            "sace-hammer {}: POISON agent {} iteration {}",
            ctx.run_id, self.idx, self.iteration
        );
        let commit_req = json!({
            "tx": {
                "tx_id": tx,
                "ref": branch,
                "auto_rebase": false,
                "auto_abort_on_error": false,
            },
            "steps": [{ "op": "commit", "message": message }],
        });
        let key = self.idempotency_key("p");
        let (ok, envelope) = self.commit(&commit_req, &key).await?;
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

    /// `test` of `--test-cmd` on the branch (delta projection).
    async fn run_tests_op(&mut self) -> Result<(), HammerError> {
        let ctx = Arc::clone(&self.ctx);
        let Some((command, args)) = ctx.cfg.test_cmd.as_ref().and_then(|cmd| cmd.split_first())
        else {
            return Ok(());
        };
        let rec = &ctx.rec;
        let run = json!({
            "tx": { "ref": ctx.cfg.branch },
            "steps": [{
                "op": "test",
                "command": command,
                "args": args,
                "projection": "delta",
            }],
        });
        let out = self
            .conn
            .call(rec, Lane::Test, "test", &run, CallOpts::default())
            .await?;
        Recorder::bump(&rec.c.tests_run);
        let passed = out.ok
            && out
                .step_result(0)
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
    agent.conn.close();
}

/// `name -> symbol_id` of every member of container `path` on `branch` (`None` when the
/// container is missing or unreadable).
pub(super) async fn container_outline(
    conn: &mut SgpConn,
    rec: &Recorder,
    lane: Lane,
    branch: &str,
    path: &str,
) -> Result<Option<BTreeMap<String, String>>, HammerError> {
    let pipeline = json!({
        "tx": { "ref": branch },
        "steps": [{ "op": "read", "scope": "container", "path": path }],
    });
    let out = match conn
        .call(rec, lane, "read_container", &pipeline, CallOpts::default())
        .await
    {
        Ok(out) if out.ok => out,
        Ok(_) | Err(HammerError::Http { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    let members = out
        .step_result(0)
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
    conn: &mut SgpConn,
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
    run_id: &str,
) -> Result<Option<String>, HammerError> {
    let token = cfg
        .tokens
        .first()
        .cloned()
        .ok_or_else(|| HammerError::Protocol("no bearer token".to_string()))?;
    let mut conn = SgpConn::new(
        Arc::clone(transport),
        token,
        format!("hammer-{run_id}-setup"),
    );
    conn.connect().await?;
    let shared = setup_with(&mut conn, cfg, rec).await;
    conn.close();
    shared
}

pub(super) async fn setup_with(
    conn: &mut SgpConn,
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
    let seed = cfg.lang.function(SHARED_SYMBOL, 0, "last writer: agent 0");
    let seed_pipeline = json!({
        "tx": {
            "ref": cfg.branch,
            "auto_rebase": true,
            "auto_abort_on_error": true,
        },
        "steps": [
            {
                "op": "create",
                "scope": "container",
                "path": shared_path,
                "language": cfg.lang.as_str(),
            },
            {
                "op": "create",
                "scope": "symbol",
                "path": shared_path,
                "body": seed,
            },
            {
                "op": "commit",
                "message": "sace-hammer: seed the shared conflict symbol",
            },
        ],
    });
    let committed = conn
        .call(rec, Lane::Compile, "seed_shared", &seed_pipeline, plain)
        .await?;
    if !committed.ok {
        return Err(HammerError::Protocol(format!(
            "seeding {shared_path} failed: {}",
            short(&committed.envelope)
        )));
    }
    resolve_symbol(conn, rec, &cfg.branch, &shared_path, SHARED_SYMBOL).await
}

/// Fork `cfg.branch` from `cfg.base_ref`; an already existing branch is reused.
pub(super) async fn create_branch(
    conn: &mut SgpConn,
    cfg: &HammerConfig,
    rec: &Recorder,
) -> Result<(), HammerError> {
    let pipeline = json!({
        "tx": { "ref": cfg.base_ref },
        "steps": [{
            "op": "branch",
            "action": "create",
            "name": cfg.branch,
            "from_ref": cfg.base_ref,
        }],
    });
    let refusal = match conn
        .call(
            rec,
            Lane::FastAst,
            "create_branch",
            &pipeline,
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

/// Whether a refused commit was a concurrency conflict (`rebase` and retry).
pub(super) fn is_conflict(envelope: &Value) -> bool {
    let text = envelope.to_string().to_ascii_lowercase();
    text.contains("conflict") || text.contains("rebase") || text.contains("stale")
}

/// A per-run id making every `Idempotency-Key` and `X-Sace-Session` unique across runs.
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
