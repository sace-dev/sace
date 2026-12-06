//! Crash-durable SGP transactions and restart-transparent sessions under a seeded DST (issue #99;
//! Model 20 `models/durable_tx_restart.qnt`, `proofs/SACE/DurableTxRestart.lean`).
//!
//! Each trace drives the REAL server (`build_router` over a `RepoRegistry` on a data dir, through
//! the in-process HTTP driver) with three SGP sessions: two of them share ONE Bearer token
//! (`agent-a`), the third uses another (`agent-b`). A seeded `SplitMix64` schedule interleaves
//! `begin_tx` (short or long lease), staging, previews, commits with an `Idempotency-Key`, commit
//! retries, aborts, lease expiry (an injected `SimClock`) and simulated server crashes: the whole
//! `AppState` / `RepoRegistry` / session table is dropped and re-opened on the same data dir, while
//! clients keep their `tx_id`s and `X-Sace-Session` values across restarts. After every step
//! (and a full sweep after every restart) it checks:
//!
//! * (a) `invNoTxIdReuse`: every issued `tx_id` is strictly above every earlier one, across restarts;
//! * (b) `invNoCrossSessionAliasing`: every call on another session's tx is refused (403), also when
//!   both sessions share the Bearer token, before and after restarts;
//! * (c) `invAckedStageDurable` + `invSessionSurvivesRestart`: every acknowledged stage is still staged
//!   after a restart (read back under the pre-crash session id, no re-`initialize`), and a commit
//!   after the restart lands exactly the acknowledged contents;
//! * (d) `invIdempotentCommit`: a commit retried with its key after a restart replays the original
//!   reply and HEAD does not move (one commit);
//! * (e) an expired lease answers `410 Gone`, also after a restart.

use sace_engine::{Clock, SimClock};
use sace_server::auth::{Role, TokenStore};
use sace_server::in_process::{InProcessSgp, SgpReply};
use sace_server::metrics::ServerMetrics;
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::{AppState, ServerConfig, build_router};
use sace_sim::SplitMix64;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const REPO: &str = "dtr";
const FILES: [&str; 3] = ["a.txt", "b.txt", "c.txt"];

/// A short lease lapses at the next clock jump; a long one never does within a trace.
const SHORT_LEASE_MS: u64 = 1_000;

const LONG_LEASE_MS: u64 = 3_600_000;
const CLOCK_JUMP_MS: u64 = 5_000;
const SEEDS: u64 = 16;
const STEPS: usize = 80;

/// One running "server process": the in-process HTTP driver over a freshly opened registry.
struct Server {
    sgp: InProcessSgp,
    state: AppState,
}

/// Boot a server on `data` (the persisted registry, repo DBs and `session.key`). Bearer tokens
/// are operator configuration (`tokens.json` in production), so the same store survives.
fn boot(data: &Path, clock: &Arc<SimClock>, tokens: &Arc<TokenStore>) -> Server {
    let mut config = RegistryConfig::new(data.to_path_buf());
    config.compiler.max_workers = 1;
    let clock: Arc<dyn Clock> = clock.clone();
    let registry = RepoRegistry::open(config, clock).unwrap();
    let state = AppState::new(
        ServerConfig {
            data_dir: data.to_path_buf(),
            rate_limit_per_sec: 0,
            ..ServerConfig::default()
        },
        Arc::clone(tokens),
        Arc::new(registry),
        Arc::new(ServerMetrics::new()),
    )
    .with_session_key_dir(data)
    .unwrap();
    let sgp = InProcessSgp::new(build_router(state.clone())).unwrap();
    Server { sgp, state }
}

/// Write the fixture repo and import it once (its own short-lived registry).
fn seed_repo(dir: &Path, data: &Path, clock: &Arc<SimClock>) {
    let root = dir.join("src");
    std::fs::create_dir_all(&root).unwrap();
    for (i, file) in FILES.iter().enumerate() {
        std::fs::write(root.join(file), format!("original {i}\n")).unwrap();
    }
    let clock: Arc<dyn Clock> = clock.clone();
    let registry = RepoRegistry::open(RegistryConfig::new(data.to_path_buf()), clock).unwrap();
    registry
        .import_repo_with_adapters(
            REPO,
            &root,
            "seed",
            vec![("text".to_string(), vec!["builtin".to_string()])],
        )
        .unwrap();
}

/// One SGP client: a bearer token and the session ID returned by its first request.
#[derive(Debug, Clone)]
struct Client {
    token: String,
    session: String,
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "test helper accepts inline json!(...) values"
)]
fn call(srv: &Server, c: &Client, key: Option<&str>, tool: &str, args: Value) -> SgpReply {
    let tx_id = args.get("tx_id").and_then(Value::as_u64);
    let pipeline = match tool {
        "head" => json!({ "steps": [{ "op": "head" }] }),
        "read_container" => {
            let mut step = json!({
                "op": "read",
                "targets": [args["path"]],
                "scope": "file",
            });
            if args.get("bodies").and_then(Value::as_bool).unwrap_or(false) {
                step["bodies"] = json!(true);
            }
            if let Some(tx) = tx_id {
                json!({
                    "tx": { "tx_id": tx, "keep_tx_on_error": true },
                    "steps": [step],
                })
            } else {
                json!({ "steps": [step] })
            }
        }
        "begin_tx" => {
            let mut tx = json!({
                "ref": args.get("ref").and_then(Value::as_str).unwrap_or("main"),
                "keep_tx_on_error": true,
            });
            if let Some(ms) = args.get("lease_ms").and_then(Value::as_u64) {
                tx["lease_ms"] = json!(ms);
            }
            json!({
                "tx": tx,
                "steps": [{ "op": "preview" }],
            })
        }
        "write_symbol" => json!({
            "tx": { "tx_id": tx_id.unwrap(), "keep_tx_on_error": true },
            "steps": [{
                "op": "edit",
                "target": args["symbol_id"],
                "body": args["body"],
            }],
        }),
        "preview_tx" => json!({
            "tx": { "tx_id": tx_id.unwrap(), "keep_tx_on_error": true },
            "steps": [{ "op": "preview" }],
        }),
        "commit" => json!({
            "tx": { "tx_id": tx_id.unwrap(), "keep_tx_on_error": true, "auto_rebase": false },
            "steps": [{ "op": "commit", "message": args["message"] }],
        }),
        "abort" => json!({
            "tx": { "tx_id": tx_id.unwrap() },
            "steps": [{ "op": "abort" }],
        }),
        "rebase_tx" => json!({
            "tx": { "tx_id": tx_id.unwrap(), "keep_tx_on_error": true },
            "steps": [{ "op": "rebase" }],
        }),
        other => panic!("unexpected dst tool: {other} ({args})"),
    };
    srv.sgp
        .post(REPO, &c.token, Some(&c.session), key, &pipeline)
        .unwrap()
}

fn initialize(_srv: &Server, token: &str) -> Client {
    static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
    Client {
        token: token.to_string(),
        session: format!("dst-sess-{}", NEXT_SESSION.fetch_add(1, Ordering::Relaxed)),
    }
}

fn result_of(reply: &SgpReply, what: &str) -> Value {
    assert_eq!(reply.status, 200, "{what}: {}", reply.body);
    assert_eq!(reply.body["ok"], json!(true), "{what}: {}", reply.body);
    if what == "begin_tx" {
        return json!({ "tx_id": reply.tx_id().expect("begin_tx tx_id") });
    }
    reply
        .step(0)
        .cloned()
        .unwrap_or_else(|| reply.body["result"].clone())
}

/// The (only) symbol of text container `path`.
fn symbol_of(srv: &Server, c: &Client, path: &str) -> String {
    let result = result_of(
        &call(srv, c, None, "read_container", json!({ "path": path })),
        "read_container",
    );
    result["containers"][0]["outline"]
        .as_array()
        .and_then(|outline| outline.iter().find_map(|m| m["symbol_id"].as_str()))
        .unwrap_or_else(|| panic!("no symbol in {path}: {result}"))
        .to_string()
}

/// Projected text of `path` at `main` (or inside open tx `tx`, as `c` sees it).
fn file_text(srv: &Server, c: &Client, tx: Option<u64>, path: &str) -> String {
    let mut args = json!({ "path": path, "bodies": true });
    if let Some(tx) = tx {
        args["tx_id"] = json!(tx);
    }
    let result = result_of(
        &call(srv, c, None, "read_container", args),
        "read_container",
    );
    result["containers"][0]["files"][path]
        .as_str()
        .unwrap_or_else(|| panic!("no file {path}: {result}"))
        .to_string()
}

fn head(srv: &Server, c: &Client) -> String {
    result_of(&call(srv, c, None, "head", json!({})), "head")["commit_id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    Committed,
    Aborted,
    Expired,
}

/// What the oracle knows about one issued tx.
#[derive(Debug, Clone)]
struct GhostTx {
    owner: usize,
    short_lease: bool,
    state: State,
    /// Acknowledged staged contents: file index -> body.
    acked: BTreeMap<usize, String>,
    /// A crash happened after a stage of this tx was acknowledged.
    crashed_since_ack: bool,
    /// `(Idempotency-Key, commit_id)` of the landed commit.
    commit: Option<(String, String)>,
    /// A crash happened after the commit landed.
    crashed_since_commit: bool,
}

/// How often each interesting interleaving was exercised (non-vacuity).
#[derive(Debug, Clone, Copy, Default)]
struct Coverage {
    begins: usize,
    restarts: usize,
    stages_acked: usize,
    stages_verified_after_restart: usize,
    cross_session_same_token_refused: usize,
    cross_session_same_token_refused_after_restart: usize,
    cross_agent_refused: usize,
    commits_landed: usize,
    commits_of_pre_crash_stages: usize,
    idempotent_replays: usize,
    idempotent_replays_after_restart: usize,
    expired_gone: usize,
    expired_gone_after_restart: usize,
    aborts: usize,
}

impl Coverage {
    fn add(&mut self, o: &Self) {
        self.begins += o.begins;
        self.restarts += o.restarts;
        self.stages_acked += o.stages_acked;
        self.stages_verified_after_restart += o.stages_verified_after_restart;
        self.cross_session_same_token_refused += o.cross_session_same_token_refused;
        self.cross_session_same_token_refused_after_restart +=
            o.cross_session_same_token_refused_after_restart;
        self.cross_agent_refused += o.cross_agent_refused;
        self.commits_landed += o.commits_landed;
        self.commits_of_pre_crash_stages += o.commits_of_pre_crash_stages;
        self.idempotent_replays += o.idempotent_replays;
        self.idempotent_replays_after_restart += o.idempotent_replays_after_restart;
        self.expired_gone += o.expired_gone;
        self.expired_gone_after_restart += o.expired_gone_after_restart;
        self.aborts += o.aborts;
    }
}

fn pick(
    ghost: &BTreeMap<u64, GhostTx>,
    rng: &mut SplitMix64,
    keep: impl Fn(&GhostTx) -> bool,
) -> Option<u64> {
    let ids: Vec<u64> = ghost
        .iter()
        .filter(|(_, g)| keep(g))
        .map(|(id, _)| *id)
        .collect();
    (!ids.is_empty()).then(|| ids[rng.gen_range(ids.len())])
}

/// (b): `c` (not the owner) is refused on `tx` for every tx-scoped tool.
fn assert_foreign_refused(srv: &Server, c: &Client, tx: u64, ctx: &str) {
    for (tool, args) in [
        ("preview_tx", json!({ "tx_id": tx })),
        ("read_container", json!({ "tx_id": tx, "path": FILES[0] })),
        ("commit", json!({ "tx_id": tx, "message": "stolen" })),
        ("abort", json!({ "tx_id": tx })),
    ] {
        let reply = call(srv, c, None, tool, args);
        assert_eq!(
            reply.status, 403,
            "{ctx}: foreign {tool} on tx {tx} was not refused: {}",
            reply.body
        );
    }
}

/// The deterministic commit message of `tx` (a retry must send the identical request).
fn commit_args(tx: u64) -> Value {
    json!({ "tx_id": tx, "message": format!("dst commit of tx {tx}") })
}

/// After a crash + restart, every tx answers exactly as before under the PRE-CRASH session ids
/// (no re-`initialize`): open txs still hold every acknowledged stage (c), expired ones answer
/// `410` (e), and every other session (same Bearer token or not) is refused (b).
fn verify_after_restart(
    srv: &Server,
    clients: &[Client],
    ghost: &BTreeMap<u64, GhostTx>,
    cov: &mut Coverage,
    ctx: &str,
) {
    for (&tx, g) in ghost {
        let owner = &clients[g.owner];
        match g.state {
            State::Open => {
                for (&f, body) in &g.acked {
                    let text = file_text(srv, owner, Some(tx), FILES[f]);
                    assert_eq!(
                        text, *body,
                        "{ctx}: (c) acknowledged stage of tx {tx} on {} lost by the restart",
                        FILES[f]
                    );
                    cov.stages_verified_after_restart += 1;
                }
            }
            State::Expired => {
                let reply = call(srv, owner, None, "preview_tx", json!({ "tx_id": tx }));
                assert_eq!(
                    reply.status, 410,
                    "{ctx}: (e) expired tx {tx} after restart: {}",
                    reply.body
                );
                cov.expired_gone_after_restart += 1;
            }
            State::Committed | State::Aborted => {}
        }
        for (i, other) in clients.iter().enumerate() {
            if i != g.owner {
                assert_foreign_refused(srv, other, tx, ctx);
                if other.token == owner.token {
                    cov.cross_session_same_token_refused_after_restart += 1;
                }
            }
        }
    }
}

/// Mark the oracle after a crash + restart.
fn note_crash(ghost: &mut BTreeMap<u64, GhostTx>) {
    for g in ghost.values_mut() {
        if g.state == State::Open && !g.acked.is_empty() {
            g.crashed_since_ack = true;
        }
        if g.commit.is_some() {
            g.crashed_since_commit = true;
        }
    }
}

/// Fresh scratch dir, fixture repo, clock and tokens; returns `(dir, data, clock, tokens, a, b)`.
fn setup(
    tag: &str,
) -> (
    PathBuf,
    PathBuf,
    Arc<SimClock>,
    Arc<TokenStore>,
    String,
    String,
) {
    let dir = std::env::temp_dir().join(format!("sace-dtr-{tag}-{}", crate::unique_suffix()));
    let data = dir.join("data");
    let clock = Arc::new(SimClock::new(1_700_000_000_000));
    seed_repo(&dir, &data, &clock);
    let tokens = Arc::new(TokenStore::new());
    let mint = |agent: &str| {
        tokens
            .mint_token(agent, Role::Commit, vec![REPO.to_string()])
            .unwrap()
            .token
    };
    let (token_a, token_b) = (mint("agent-a"), mint("agent-b"));
    (dir, data, clock, tokens, token_a, token_b)
}

/// One seeded trace; panics with the seed and step on the first invariant violation.
#[expect(
    clippy::too_many_lines,
    reason = "one seeded scheduler loop: every arm is a protocol step with its oracle check"
)]
fn run_trace(seed: u64) -> Coverage {
    let (dir, data, clock, tokens, token_a, token_b) = setup(&format!("seed{seed}"));
    let mut srv = boot(&data, &clock, &tokens);
    // Two sessions share ONE Bearer token (agent-a); the third is another agent.
    let clients = vec![
        initialize(&srv, &token_a),
        initialize(&srv, &token_a),
        initialize(&srv, &token_b),
    ];
    let symbols: Vec<String> = FILES
        .iter()
        .map(|f| symbol_of(&srv, &clients[0], f))
        .collect();
    let mut rng = SplitMix64::new(0x00d7_0099 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut ghost: BTreeMap<u64, GhostTx> = BTreeMap::new();
    let mut last_issued: Option<u64> = None;
    let mut cov = Coverage::default();

    for step in 0..STEPS {
        let ctx = format!("seed {seed} step {step}");
        let s = rng.gen_range(clients.len());
        let c = &clients[s];
        match rng.gen_range(100) {
            0..=13 => {
                let short_lease = rng.gen_range(4) == 0;
                let lease_ms = if short_lease {
                    SHORT_LEASE_MS
                } else {
                    LONG_LEASE_MS
                };
                let result = result_of(
                    &call(&srv, c, None, "begin_tx", json!({ "lease_ms": lease_ms })),
                    &ctx,
                );
                let tx = result["tx_id"].as_u64().unwrap();
                // (a) never reused, never regressing, across every restart so far.
                if let Some(last) = last_issued {
                    assert!(tx > last, "{ctx}: (a) tx id {tx} issued after {last}");
                }
                assert!(!ghost.contains_key(&tx), "{ctx}: (a) tx id {tx} reissued");
                last_issued = Some(tx);
                ghost.insert(
                    tx,
                    GhostTx {
                        owner: s,
                        short_lease,
                        state: State::Open,
                        acked: BTreeMap::new(),
                        crashed_since_ack: false,
                        commit: None,
                        crashed_since_commit: false,
                    },
                );
                cov.begins += 1;
            }
            14..=43 => {
                let foreign = rng.gen_range(10) < 3;
                let target = if foreign {
                    pick(&ghost, &mut rng, |g| g.owner != s)
                } else {
                    pick(&ghost, &mut rng, |g| {
                        g.owner == s && matches!(g.state, State::Open | State::Expired)
                    })
                };
                let Some(tx) = target else {
                    continue;
                };
                let f = rng.gen_range(FILES.len());
                let body = format!("seed {seed} step {step} tx {tx}\n");
                let reply = call(
                    &srv,
                    c,
                    None,
                    "write_symbol",
                    json!({ "tx_id": tx, "symbol_id": symbols[f], "body": body }),
                );
                let Some(g) = ghost.get_mut(&tx) else {
                    continue;
                };
                if g.owner != s {
                    // (b) another session, even with the SAME Bearer token.
                    assert_eq!(
                        reply.status, 403,
                        "{ctx}: (b) foreign stage: {}",
                        reply.body
                    );
                    if clients[g.owner].token == c.token {
                        cov.cross_session_same_token_refused += 1;
                    } else {
                        cov.cross_agent_refused += 1;
                    }
                } else if g.state == State::Expired {
                    assert_eq!(
                        reply.status, 410,
                        "{ctx}: (e) stage on expired tx: {}",
                        reply.body
                    );
                    cov.expired_gone += 1;
                } else {
                    result_of(&reply, &ctx);
                    g.acked.insert(f, body);
                    cov.stages_acked += 1;
                }
            }
            44..=51 => {
                let Some(tx) = pick(&ghost, &mut rng, |g| {
                    g.owner == s && matches!(g.state, State::Open | State::Expired)
                }) else {
                    continue;
                };
                let reply = call(&srv, c, None, "preview_tx", json!({ "tx_id": tx }));
                if ghost[&tx].state == State::Expired {
                    assert_eq!(reply.status, 410, "{ctx}: (e) preview: {}", reply.body);
                    cov.expired_gone += 1;
                } else {
                    assert_eq!(reply.status, 200, "{ctx}: preview: {}", reply.body);
                }
            }
            52..=65 => {
                let Some(tx) = pick(&ghost, &mut rng, |g| {
                    g.owner == s && matches!(g.state, State::Open | State::Expired)
                }) else {
                    continue;
                };
                let key = format!("commit-{tx}");
                let before = head(&srv, c);
                let reply = call(&srv, c, Some(&key), "commit", commit_args(tx));
                let Some(g) = ghost.get_mut(&tx) else {
                    continue;
                };
                if g.state == State::Expired {
                    assert_eq!(reply.status, 410, "{ctx}: (e) commit: {}", reply.body);
                    cov.expired_gone += 1;
                    continue;
                }
                assert_eq!(reply.status, 200, "{ctx}: commit: {}", reply.body);
                if reply.ok() {
                    let commit_id = reply.step(0).unwrap()["commit_id"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    assert_ne!(commit_id, before, "{ctx}: commit did not move HEAD");
                    // (c) the commit lands exactly the acknowledged contents.
                    for (&f, body) in &g.acked {
                        assert_eq!(
                            file_text(&srv, c, None, FILES[f]),
                            *body,
                            "{ctx}: (c) tx {tx} committed without its acknowledged {}",
                            FILES[f]
                        );
                    }
                    if g.crashed_since_ack {
                        cov.commits_of_pre_crash_stages += 1;
                    }
                    g.state = State::Committed;
                    g.commit = Some((key, commit_id));
                    cov.commits_landed += 1;
                } else {
                    // Refused (nothing staged, or a write conflict with a landed commit): the tx
                    // stays open; abort it to keep the oracle simple.
                    result_of(&call(&srv, c, None, "abort", json!({ "tx_id": tx })), &ctx);
                    g.state = State::Aborted;
                    cov.aborts += 1;
                }
            }
            66..=73 => {
                let Some(tx) = pick(&ghost, &mut rng, |g| g.commit.is_some()) else {
                    continue;
                };
                let g = &ghost[&tx];
                let Some((key, commit_id)) = g.commit.clone() else {
                    continue;
                };
                let owner = &clients[g.owner];
                let before = head(&srv, owner);
                // (d) the retry is answered from the durable log: same reply, HEAD unmoved.
                let replay = result_of(
                    &call(&srv, owner, Some(&key), "commit", commit_args(tx)),
                    &ctx,
                );
                assert_eq!(
                    replay["commit_id"].as_str(),
                    Some(commit_id.as_str()),
                    "{ctx}: (d) commit retry of tx {tx} did not replay its reply"
                );
                assert_eq!(
                    head(&srv, owner),
                    before,
                    "{ctx}: (d) retry committed twice"
                );
                cov.idempotent_replays += 1;
                if g.crashed_since_commit {
                    cov.idempotent_replays_after_restart += 1;
                }
                // The same key from another session never replays (nor re-runs) it.
                let other = &clients[(g.owner + 1) % clients.len()];
                let stolen = call(&srv, other, Some(&key), "commit", commit_args(tx));
                assert_eq!(
                    stolen.status, 403,
                    "{ctx}: (b) foreign retry: {}",
                    stolen.body
                );
            }
            74..=78 => {
                let Some(tx) = pick(&ghost, &mut rng, |g| g.owner == s && g.state == State::Open)
                else {
                    continue;
                };
                result_of(&call(&srv, c, None, "abort", json!({ "tx_id": tx })), &ctx);
                if let Some(g) = ghost.get_mut(&tx) {
                    g.state = State::Aborted;
                }
                cov.aborts += 1;
            }
            79..=86 => {
                clock.advance(CLOCK_JUMP_MS);
                for g in ghost.values_mut() {
                    if g.state == State::Open && g.short_lease {
                        g.state = State::Expired;
                    }
                }
            }
            _ => {
                // Crash + restart: RAM (sessions, engine txs, caches) is gone; SQLite and
                // `session.key` survive. Clients keep their ids and session tokens.
                drop(srv);
                srv = boot(&data, &clock, &tokens);
                cov.restarts += 1;
                note_crash(&mut ghost);
                verify_after_restart(&srv, &clients, &ghost, &mut cov, &ctx);
            }
        }
    }
    drop(srv);
    let srv = boot(&data, &clock, &tokens);
    note_crash(&mut ghost);
    verify_after_restart(
        &srv,
        &clients,
        &ghost,
        &mut cov,
        &format!("seed {seed} final"),
    );
    cov.restarts += 1;
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
    cov
}

/// `begin_tx` with `lease_ms`; the issued id.
fn begin(srv: &Server, c: &Client, lease_ms: u64) -> u64 {
    result_of(
        &call(srv, c, None, "begin_tx", json!({ "lease_ms": lease_ms })),
        "begin_tx",
    )["tx_id"]
        .as_u64()
        .unwrap()
}

/// Stage `body` as symbol `sym` in `tx` (the detached staging path).
fn stage(srv: &Server, c: &Client, tx: u64, sym: &str, body: &str) -> SgpReply {
    call(
        srv,
        c,
        None,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": sym, "body": body }),
    )
}

#[test]
fn durable_tx_restart_scripted_crash_keeps_ids_sessions_stages_and_commits_exact() {
    let (dir, data, clock, tokens, token_a, token_b) = setup("scripted");
    let srv = boot(&data, &clock, &tokens);
    let a1 = initialize(&srv, &token_a);
    let a2 = initialize(&srv, &token_a);
    let b = initialize(&srv, &token_b);
    let sym0 = symbol_of(&srv, &a1, FILES[0]);
    let sym1 = symbol_of(&srv, &a1, FILES[1]);
    let t1 = begin(&srv, &a1, LONG_LEASE_MS);
    let t2 = begin(&srv, &a1, SHORT_LEASE_MS);
    let t3 = begin(&srv, &a1, LONG_LEASE_MS);
    assert!(t1 >= 1 && t1 < t2 && t2 < t3);
    result_of(
        &stage(&srv, &a1, t1, &sym0, "staged before the crash\n"),
        "stage t1",
    );
    result_of(
        &stage(&srv, &a1, t3, &sym1, "committed before the crash\n"),
        "stage t3",
    );
    // (b) before the crash: the second session of the SAME token is refused.
    assert_eq!(stage(&srv, &a2, t1, &sym0, "hijack\n").status, 403);
    assert_foreign_refused(&srv, &a2, t1, "before crash");
    assert_foreign_refused(&srv, &b, t1, "before crash");
    let committed = result_of(
        &call(&srv, &a1, Some("k3"), "commit", commit_args(t3)),
        "commit t3",
    );
    let c3 = committed["commit_id"].as_str().unwrap().to_string();
    clock.advance(CLOCK_JUMP_MS);

    // Crash + restart on the same data dir.
    drop(srv);
    let srv = boot(&data, &clock, &tokens);

    // (c) the pre-crash session id works without re-initialize, and the acked stage survived.
    assert_eq!(
        file_text(&srv, &a1, Some(t1), FILES[0]),
        "staged before the crash\n"
    );
    // (b) after the crash: still refused for the same-token second session and the other agent.
    assert_foreign_refused(&srv, &a2, t1, "after crash");
    assert_foreign_refused(&srv, &b, t1, "after crash");
    // (d) the commit retry replays and commits nothing new.
    let head_before = head(&srv, &a1);
    let replay = result_of(
        &call(&srv, &a1, Some("k3"), "commit", commit_args(t3)),
        "retry t3",
    );
    assert_eq!(replay["commit_id"].as_str(), Some(c3.as_str()));
    assert_eq!(head(&srv, &a1), head_before);
    // (e) the short lease lapsed before the crash: still 410 after it.
    let gone = call(&srv, &a1, None, "preview_tx", json!({ "tx_id": t2 }));
    assert_eq!(gone.status, 410, "{}", gone.body);
    // (a) the next id continues past every pre-crash id.
    let t4 = begin(&srv, &a2, LONG_LEASE_MS);
    assert!(
        t4 > t3,
        "tx id {t4} reused / regressed after restart (last {t3})"
    );
    // The surviving tx commits exactly its acknowledged stage.
    result_of(
        &call(&srv, &a1, Some("k1"), "commit", commit_args(t1)),
        "commit t1",
    );
    assert_eq!(
        file_text(&srv, &a1, None, FILES[0]),
        "staged before the crash\n"
    );
    assert_eq!(
        file_text(&srv, &a1, None, FILES[1]),
        "committed before the crash\n"
    );
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The edges the seeded trace never reaches: a crash between the `Committing` intent and Phase 2
/// (the tx is expired, `410`, never resurrected, nothing lands); committed and aborted txs stay
/// closed across a restart (a keyless retry is refused and HEAD does not move); and a `rebase_tx`
/// (the locked, persist-under-lock path) persists its moved base, which the restarted server
/// re-opens and commits from.
#[test]
fn durable_tx_restart_mid_commit_crash_closed_txs_and_rebased_base() {
    let (dir, data, clock, tokens, token_a, _token_b) = setup("edges");
    let srv = boot(&data, &clock, &tokens);
    let a = initialize(&srv, &token_a);
    let sym0 = symbol_of(&srv, &a, FILES[0]);
    let sym1 = symbol_of(&srv, &a, FILES[1]);
    let sym2 = symbol_of(&srv, &a, FILES[2]);
    let original2 = file_text(&srv, &a, None, FILES[2]);
    let rebased = begin(&srv, &a, LONG_LEASE_MS);
    let landed = begin(&srv, &a, LONG_LEASE_MS);
    let mid = begin(&srv, &a, LONG_LEASE_MS);
    let aborted = begin(&srv, &a, LONG_LEASE_MS);
    result_of(
        &stage(&srv, &a, rebased, &sym0, "rebased, then committed\n"),
        "stage rebased",
    );
    result_of(
        &stage(&srv, &a, landed, &sym1, "landed before the crash\n"),
        "stage landed",
    );
    result_of(
        &stage(&srv, &a, mid, &sym2, "crashed mid-commit\n"),
        "stage mid",
    );
    result_of(
        &call(&srv, &a, None, "abort", json!({ "tx_id": aborted })),
        "abort",
    );
    result_of(
        &call(&srv, &a, None, "commit", commit_args(landed)),
        "commit landed",
    );

    // The locked path: `rebase_tx` onto the moved HEAD persists the new base before it acks.
    let repo = srv.state.registry.open_or_get(REPO).unwrap();
    let base_before = repo.sgp_tx_binding(rebased).unwrap().base_snapshot_id;
    result_of(
        &call(&srv, &a, None, "rebase_tx", json!({ "tx_id": rebased })),
        "rebase_tx",
    );
    let rebased_base = repo.sgp_tx_binding(rebased).unwrap().base_snapshot_id;
    assert_ne!(
        rebased_base, base_before,
        "rebase_tx was acknowledged but its moved base was not persisted"
    );

    // Crash after the `Committing` intent is durable but before Phase 2 ran.
    assert!(
        repo.store()
            .mark_sgp_tx_committing(mid, clock.now_ms())
            .unwrap()
    );
    drop(repo);
    let head_before = head(&srv, &a);
    drop(srv);
    let srv = boot(&data, &clock, &tokens);

    // Mid-commit: expired (410), never re-opened, nothing of it landed.
    for tool in ["commit", "preview_tx"] {
        let gone = call(&srv, &a, None, tool, commit_args(mid));
        assert_eq!(
            gone.status, 410,
            "mid-commit tx {mid} {tool}: {}",
            gone.body
        );
    }
    assert_eq!(head(&srv, &a), head_before);
    assert_eq!(file_text(&srv, &a, None, FILES[2]), original2);

    // Closed txs stay closed: a keyless retry of a committed or aborted tx is refused.
    for tx in [landed, aborted] {
        let again = call(&srv, &a, None, "commit", commit_args(tx));
        assert_eq!(again.status, 403, "closed tx {tx}: {}", again.body);
        assert_eq!(
            head(&srv, &a),
            head_before,
            "closed tx {tx} committed again"
        );
    }

    // The rebased tx is re-opened on its rebased base and commits exactly its stage.
    let repo = srv.state.registry.open_or_get(REPO).unwrap();
    assert_eq!(
        repo.sgp_tx_binding(rebased).unwrap().base_snapshot_id,
        rebased_base
    );
    result_of(
        &call(&srv, &a, None, "commit", commit_args(rebased)),
        "commit rebased",
    );
    assert_eq!(
        file_text(&srv, &a, None, FILES[0]),
        "rebased, then committed\n"
    );
    assert_eq!(
        file_text(&srv, &a, None, FILES[1]),
        "landed before the crash\n"
    );
    assert_eq!(repo.sgp().open_tx_count(), 0);
    assert_eq!(
        repo.store().stats().active_pins,
        0,
        "closing every tx after crash/restart must release every snapshot pin"
    );
    drop(repo);
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A refused commit (here a same-symbol conflict) flips the durable row `Committing` and back to
/// `Open`: the tx stays alive, a LATER acknowledged stage is still persisted, and a crash re-opens
/// the tx with that stage (it is never expired as if it had crashed mid-commit).
#[test]
fn durable_tx_restart_refused_commit_reopens_the_row_and_later_stages_persist() {
    let (dir, data, clock, tokens, token_a, _token_b) = setup("refused");
    let srv = boot(&data, &clock, &tokens);
    let a = initialize(&srv, &token_a);
    let sym0 = symbol_of(&srv, &a, FILES[0]);
    let sym1 = symbol_of(&srv, &a, FILES[1]);
    let winner = begin(&srv, &a, LONG_LEASE_MS);
    let loser = begin(&srv, &a, LONG_LEASE_MS);
    result_of(&stage(&srv, &a, winner, &sym1, "winner\n"), "stage winner");
    result_of(&stage(&srv, &a, loser, &sym1, "loser\n"), "stage loser");
    result_of(
        &call(&srv, &a, None, "commit", commit_args(winner)),
        "commit winner",
    );
    let head_before = head(&srv, &a);
    let refused = call(&srv, &a, None, "commit", commit_args(loser));
    assert!(
        !refused.ok(),
        "a same-symbol conflict must be refused: {}",
        refused.body
    );
    assert_eq!(head(&srv, &a), head_before);
    let repo = srv.state.registry.open_or_get(REPO).unwrap();
    assert_eq!(
        repo.sgp_tx_binding(loser).unwrap().state,
        sace_store_sqlite::durable_tx::SgpTxState::Open,
        "a refused commit re-opens the durable row"
    );
    drop(repo);
    result_of(
        &stage(&srv, &a, loser, &sym0, "staged after a refused commit\n"),
        "stage after refusal",
    );

    drop(srv);
    let srv = boot(&data, &clock, &tokens);
    assert_eq!(
        file_text(&srv, &a, Some(loser), FILES[0]),
        "staged after a refused commit\n"
    );
    assert_eq!(file_text(&srv, &a, Some(loser), FILES[1]), "loser\n");
    result_of(
        &call(&srv, &a, None, "abort", json!({ "tx_id": loser })),
        "abort loser",
    );
    drop(srv);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn durable_tx_restart_dst_holds_every_invariant_across_crashes() {
    let mut total = Coverage::default();
    for seed in 0..SEEDS {
        total.add(&run_trace(seed));
    }
    println!("durable_tx_restart DST coverage over {SEEDS} seeds x {STEPS} steps: {total:?}");
    // Non-vacuity: every protected interleaving actually happened.
    assert!(total.begins > 0 && total.restarts > 0, "{total:?}");
    assert!(total.stages_verified_after_restart > 0, "{total:?}");
    assert!(total.cross_session_same_token_refused > 0, "{total:?}");
    assert!(
        total.cross_session_same_token_refused_after_restart > 0,
        "{total:?}"
    );
    assert!(total.cross_agent_refused > 0, "{total:?}");
    assert!(total.commits_landed > 0, "{total:?}");
    assert!(total.commits_of_pre_crash_stages > 0, "{total:?}");
    assert!(total.idempotent_replays_after_restart > 0, "{total:?}");
    assert!(total.expired_gone_after_restart > 0, "{total:?}");
}
