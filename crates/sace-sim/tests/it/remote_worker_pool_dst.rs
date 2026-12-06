//! Issue #100 / Model 26 (`models/remote_worker_pool.qnt`, `proofs/SACE/RemoteWorkerPool.lean`):
//! self-healing supervised sidecars, per-slot isolated adapter caches and the fast AST staging lane.
//!
//! * (a) `fast_lane_stages_while_every_compiler_worker_is_blocked_in_validate_scoped`: with the
//!   commit guard AND every compiler-pool worker parked in a slow `validate_scoped`, staging still
//!   lands on the dedicated fast AST lane within 200 ms.
//! * (b) `every_router_slot_gets_a_private_scratch_and_target_dir`: a real sidecar of every router
//!   slot (guard, fast, `w0`..) reports its own `SACE_RS_SCRATCH_DIR` / `SACE_RS_TARGET_DIR`.
//! * (c) `killing_the_sidecar_mid_validate_fails_closed_and_respawns_the_next_generation`: `kill -9`
//!   of a real sidecar child mid-flight fails `validate_scoped` closed, respawns at `generation + 1`,
//!   and later calls succeed without `Broken pipe`.
//! * (d) a seeded DST: [`Pool`] is an executable reference of the supervisor protocol the Quint model
//!   and the Lean proof verify (dispatch, execute, crash / OOM, stale replies of older generations,
//!   respawn, retry or fail closed), checking `invFailClosedValidation`,
//!   `invNoCrossSnapshotContamination`, `invNoPermanentWedge` and `invStaleGenRejected` after EVERY
//!   step; each planted Quint bug is re-planted and caught by its target invariant on fixed seeds.
//!   A second seeded schedule drives `kill -9` chaos against a REAL supervised `StdioAdapter`.

use sace_engine::{Clock, CompatClass, LanguageAdapter, SimClock, SoundnessMode};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use sace_server::compiler_pool::CompilerPoolConfig;
use sace_server::registry::{
    FAST_SLOT, GUARD_SLOT, LiveRouters, RegistryConfig, RepoHandle, RepoRegistry, worker_slot,
};
use sace_server::sgp_http::SgpBackend;
use sace_sim::SplitMix64;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

/// Bound on waiting for a gated call, a sidecar or a reply (never reached when the test passes).
const PATIENCE: Duration = Duration::from_mins(1);

/// Issue #100's latency bound for a staging call while every compiler worker is busy.
const FAST_STAGE_BUDGET: Duration = Duration::from_millis(200);

/// Compiler-pool workers of every repo these tests open.
const COMPILER_WORKERS: usize = 3;

/// A fresh, empty, process-unique scratch directory.
fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("sace-remote-worker-pool")
        .join(format!("{tag}-{}", crate::unique_suffix()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sym(id: &str, ctr: &str, body: &str, calls: &[&str]) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "test".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: format!("{id} helper"),
        contract: Contract::new("test", format!("fn {id}()")),
        refs: calls
            .iter()
            .map(|to| DependencyEdge {
                to: (*to).to_string(),
                kind: EdgeKind::Calls,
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

/// `alpha` called by `beta` (same file) and `gamma` (another file).
fn seed_snapshot() -> Snapshot {
    let syms = [
        sym("alpha", "ctr_a", "fn alpha() {}", &[]),
        sym("beta", "ctr_a", "fn beta() { alpha() }", &["alpha"]),
        sym("gamma", "ctr_b", "fn gamma() { alpha() }", &["alpha"]),
    ];
    let mut containers = BTreeMap::new();
    for (cid, path) in [("ctr_a", "src/a.test"), ("ctr_b", "src/b.test")] {
        let mut ctr = Container::new(cid, "test", "module", path, false);
        ctr.members = syms
            .iter()
            .filter(|sv| sv.container_id == cid)
            .map(|sv| sv.symbol_id.clone())
            .collect();
        ctr.rehash();
        containers.insert(cid.to_string(), ctr);
    }
    let symbols = syms
        .into_iter()
        .map(|sv| (sv.symbol_id.clone(), sv))
        .collect();
    Snapshot::from_maps(symbols, containers)
}

/// One tool request on the repository backend, using `session`.
fn call(handle: &RepoHandle, session: &str, tool: &str, args: &Value) -> Value {
    let msg = json!({
        "jsonrpc": "2.0", "id": 9, "method": "tools/call",
        "params": { "name": tool, "arguments": args },
    });
    handle
        // via SgpBackend
        .handle_jsonrpc(session, &msg)
        .unwrap_or_else(|| panic!("{tool}: a tools/call always replies"))
}

/// The `{ok, warnings, result}` tool response inside `reply`, asserting it succeeded.
fn tool_ok(tool: &str, reply: &Value) -> Value {
    let resp: Value = reply
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| panic!("{tool}: not a tool reply: {reply}"));
    assert_eq!(resp["ok"], json!(true), "{tool}: {resp}");
    resp
}

fn begin(handle: &RepoHandle, session: &str) -> u64 {
    let begun = tool_ok(
        "begin_tx",
        &call(handle, session, "begin_tx", &json!({ "agent_id": session })),
    );
    begun["result"]["tx_id"].as_u64().unwrap()
}

/// Wall clock of issue #100's 200 ms staging bound. The structural check (every validation still
/// blocked when the staging reply arrives) is the primary assertion; this bound only guards
/// against a lane that is technically free but slow.
#[expect(
    clippy::disallowed_methods,
    reason = "asserted latency bound of issue #100; never feeds engine state"
)]
fn monotonic_now() -> std::time::Instant {
    std::time::Instant::now()
}

/// Holds every gated adapter call until the test opens it.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    opened: Condvar,
}

impl Gate {
    fn wait(&self) {
        // Bounded (~PATIENCE) without reading a clock: 20 ms waits.
        let mut open = self.open.lock().unwrap();
        for _ in 0..PATIENCE.as_millis() / 20 {
            if *open {
                break;
            }
            open = self
                .opened
                .wait_timeout(open, Duration::from_millis(20))
                .unwrap()
                .0;
        }
    }

    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_all();
    }
}

/// An in-process adapter instance with ONE pipe, like a stdio sidecar: every call holds `pipe`.
/// A gated instance's `validate_scoped` reports itself on `entered`, then blocks (still holding
/// its pipe) until the gate opens, so any other call on that instance waits behind it.
struct GatedAdapter {
    name: String,
    gated: bool,
    gate: Arc<Gate>,
    entered: Mutex<mpsc::Sender<String>>,
    pipe: Mutex<()>,
}

impl LanguageAdapter for GatedAdapter {
    fn language(&self) -> &'static str {
        "test"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        let _pipe = self.pipe.lock().unwrap();
        BTreeMap::new()
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }
    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(
        &self,
        _overlay: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let _pipe = self.pipe.lock().unwrap();
        let _ = self.entered.lock().unwrap().send(self.name.clone());
        if self.gated {
            self.gate.wait();
        }
        Ok(())
    }
    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("projection unsupported by the gated test adapter".into())
    }
    fn analyze_symbol(
        &self,
        _overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let _pipe = self.pipe.lock().unwrap();
        Ok((symbol.refs.clone(), symbol.contract.clone()))
    }
}

/// A seeded repo whose commit guard and every compiler-pool worker are GATED adapters and whose
/// fast AST staging lane is an ungated one.
struct GatedRepo {
    _reg: RepoRegistry,
    handle: Arc<RepoHandle>,
    gate: Arc<Gate>,
    entered: mpsc::Receiver<String>,
    /// The guard plus every pool worker: the instances the repo's slots route to.
    validators: Vec<Arc<dyn LanguageAdapter>>,
    dir: PathBuf,
}

impl Drop for GatedRepo {
    fn drop(&mut self) {
        self.gate.release();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open_gated_repo() -> GatedRepo {
    let dir = scratch_dir("fast-lane");
    let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
    let mut config = RegistryConfig::new(dir.join("data"));
    config.compiler = CompilerPoolConfig {
        max_workers: COMPILER_WORKERS,
        max_queue_depth: 8,
        retry_after_secs: 1,
    };
    let reg = RepoRegistry::open(config, clock).unwrap();
    reg.import_snapshot(
        reg.new_entry("rwp", None, Vec::new()).unwrap(),
        "seed",
        seed_snapshot(),
    )
    .unwrap();
    let handle = reg.open_or_get("rwp").unwrap();
    let gate = Arc::new(Gate::default());
    let (sent, entered) = mpsc::channel();
    let make = |name: &str, gated: bool| -> Arc<dyn LanguageAdapter> {
        Arc::new(GatedAdapter {
            name: name.to_owned(),
            gated,
            gate: Arc::clone(&gate),
            entered: Mutex::new(sent.clone()),
            pipe: Mutex::new(()),
        })
    };
    let guard = make(GUARD_SLOT, true);
    let workers: Vec<Arc<dyn LanguageAdapter>> = (0..handle.worker_count())
        .map(|i| make(&worker_slot(i), true))
        .collect();
    let mut validators = vec![Arc::clone(&guard)];
    validators.extend(workers.iter().cloned());
    handle.install_routers(
        LiveRouters {
            guard,
            fast: make(FAST_SLOT, false),
            workers,
        },
        handle.adapter_specs(),
    );
    GatedRepo {
        _reg: reg,
        handle,
        gate,
        entered,
        validators,
        dir,
    }
}

/// `write_symbol`, `stage_batch` and `create_symbol` on tx `tx`.
fn staging_calls(tx: u64) -> Vec<(&'static str, Value)> {
    vec![
        (
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": "alpha", "body": "fn alpha() { 1 }" }),
        ),
        (
            "stage_batch",
            json!({ "tx_id": tx, "ops": [
                { "op": "write_symbol", "symbol_id": "beta", "body": "fn beta() { alpha(); 2 }" }
            ] }),
        ),
        (
            "create_symbol",
            json!({ "tx_id": tx, "path": "src/b.test", "body": "fn fresh() {}", "display_name": "fresh",
                "kind": "function", "namespace": "value", "contract_surface": "fn fresh()" }),
        ),
    ]
}

/// (a) Issue #100: with the commit guard AND every compiler-pool worker parked inside a slow
/// `validate_scoped` (each holding its one pipe, like a stdio sidecar), `write_symbol`,
/// `stage_batch` and `create_symbol` still land on the fast AST lane within
/// [`FAST_STAGE_BUDGET`], while every validation is still blocked. Before the fast lane, staging
/// parsed on the guard (outside a Tokio runtime) or on a pool worker, i.e. behind a validation.
#[test]
fn fast_lane_stages_while_every_compiler_worker_is_blocked_in_validate_scoped() {
    let repo = open_gated_repo();
    let tx = begin(&repo.handle, "agent-fast");
    let overlay = seed_snapshot();
    let to_check = BTreeSet::from(["alpha".to_owned()]);
    std::thread::scope(|scope| {
        let verdicts: Vec<_> = repo
            .validators
            .iter()
            .map(|validator| {
                let (sent, received) = mpsc::channel();
                let (overlay, to_check) = (&overlay, &to_check);
                scope.spawn(move || {
                    let _ = sent.send(validator.validate_scoped(overlay, to_check));
                });
                received
            })
            .collect();
        let mut blocked = BTreeSet::new();
        while blocked.len() < repo.validators.len() {
            blocked.insert(
                repo.entered
                    .recv_timeout(PATIENCE)
                    .expect("a validation never started"),
            );
        }
        assert_eq!(blocked.len(), COMPILER_WORKERS + 1, "{blocked:?}");
        for (tool, args) in staging_calls(tx) {
            let (sent, received) = mpsc::channel();
            let handle = &repo.handle;
            let started = monotonic_now();
            scope.spawn(move || {
                let _ = sent.send(call(handle, "agent-fast", tool, &args));
            });
            let reply = received
                .recv_timeout(PATIENCE)
                .unwrap_or_else(|_| panic!("{tool} waited for a blocked compiler worker"));
            let took = monotonic_now().saturating_duration_since(started);
            println!("fast lane: {tool} answered in {took:?} with every compiler worker busy");
            assert!(
                took < FAST_STAGE_BUDGET,
                "{tool} took {took:?} while every compiler worker was busy"
            );
            assert!(reply.get("error").is_none(), "{tool}: {reply}");
            tool_ok(tool, &reply);
        }
        assert!(
            verdicts.iter().all(|v| v.try_recv().is_err()),
            "a validation finished before the gate opened"
        );
        repo.gate.release();
        for verdict in verdicts {
            let verdict = verdict
                .recv_timeout(PATIENCE)
                .expect("a validation never finished");
            assert!(verdict.is_ok(), "{verdict:?}");
        }
    });
    let read = tool_ok(
        "read_symbol",
        &call(
            &repo.handle,
            "agent-fast",
            "read_symbol",
            &json!({ "symbol_id": "alpha", "tx_id": tx }),
        ),
    );
    assert_eq!(read["result"]["symbol"]["body"], json!("fn alpha() { 1 }"));
}

/// Poll `ready` (10 ms steps, bounded by ~60 s) without reading a clock.
#[cfg(unix)]
fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..6_000 {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

/// A JSON-RPC sidecar that reports its `SACE_RS_SCRATCH_DIR` / `SACE_RS_TARGET_DIR` into
/// `$SACE_RS_SCRATCH_DIR/slot-env` (atomically) at startup, then answers every call.
#[cfg(unix)]
const ENV_REPORTING_SIDECAR: &str = r#"out="$SACE_RS_SCRATCH_DIR/slot-env"
printf '%s\n%s\n' "$SACE_RS_SCRATCH_DIR" "$SACE_RS_TARGET_DIR" > "$out.tmp" && mv "$out.tmp" "$out"
while IFS= read -r line; do
  printf '%s\n' '{"id":0,"ok":true,"result":null}'
done"#;

/// (b) Issue #100: every router slot of a repo (commit guard, fast AST lane, compiler workers
/// `w0`..) spawns its REAL sidecar with its own `SACE_RS_SCRATCH_DIR` / `SACE_RS_TARGET_DIR`
/// under `{data_dir}/adapter-cache/{repo_id}/{slot}/{scratch,target}`: no two slots share a
/// mirror (or its `.sace.lock` / `.sace-target.lock`).
#[cfg(unix)]
#[test]
fn every_router_slot_gets_a_private_scratch_and_target_dir() {
    let dir = scratch_dir("slot-dirs");
    let data = dir.join("data");
    let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
    let mut config = RegistryConfig::new(&data);
    config.compiler = CompilerPoolConfig {
        max_workers: COMPILER_WORKERS,
        max_queue_depth: 8,
        retry_after_secs: 1,
    };
    let reg = RepoRegistry::open(config, clock).unwrap();
    let sidecar = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        ENV_REPORTING_SIDECAR.to_owned(),
    ];
    reg.import_snapshot(
        reg.new_entry("rwp", None, vec![("rust".to_owned(), sidecar)])
            .unwrap(),
        "seed",
        seed_snapshot(),
    )
    .unwrap();
    let handle = reg.open_or_get("rwp").unwrap();
    let root = data.join("adapter-cache").join("rwp");
    assert_eq!(handle.adapter_cache_dir(), Some(root.as_path()));
    let mut slots = vec![GUARD_SLOT.to_owned(), FAST_SLOT.to_owned()];
    slots.extend((0..COMPILER_WORKERS).map(worker_slot));
    for slot in &slots {
        let (scratch, _) = sace_server::registry::adapter_slot_dirs(&root, slot);
        assert!(!scratch.join("slot-env").exists(), "open started {slot}");
    }

    let old = Contract::new("rust", "old");
    let new = Contract::new("rust", "new");
    let _ = handle.adapter().classify_compat(&old, &new);
    let _ = handle.fast_adapter().classify_compat(&old, &new);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    let mut leases = Vec::new();
    for _ in 0..COMPILER_WORKERS {
        let acquire = std::pin::pin!(handle.compiler_pool().acquire());
        let std::task::Poll::Ready(Ok(mut lease)) = acquire.poll(&mut context) else {
            panic!("an unused compiler slot should be immediately available");
        };
        lease
            .run_inline(|adapter| adapter.classify_compat(&old, &new))
            .unwrap();
        leases.push(lease);
    }
    drop(leases);

    let mut scratches = BTreeSet::new();
    let mut targets = BTreeSet::new();
    for slot in &slots {
        let (scratch, target) = sace_server::registry::adapter_slot_dirs(&root, slot);
        assert_eq!(scratch, root.join(slot).join("scratch"), "{slot}");
        assert_eq!(target, root.join(slot).join("target"), "{slot}");
        let report = scratch.join("slot-env");
        wait_until(&format!("the `{slot}` sidecar's env report"), || {
            report.is_file()
        });
        let text = std::fs::read_to_string(&report).unwrap();
        let reported: Vec<&str> = text.lines().collect();
        assert_eq!(
            reported,
            [scratch.to_str().unwrap(), target.to_str().unwrap()],
            "slot `{slot}` got another slot's dirs"
        );
        assert!(scratches.insert(scratch), "{slot}: shared scratch dir");
        assert!(targets.insert(target), "{slot}: shared target dir");
    }
    assert_eq!(scratches.len(), COMPILER_WORKERS + 2);
    drop(handle);
    drop(reg);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A scripted JSON-RPC sidecar (`$1` = slow-once marker, `$2` = crash-once marker): the first
/// `validate_scoped` creates `$1` and then hangs (a slow `cargo check`) until killed, the first
/// `classify_compat` creates `$2` and exits (a crash / OOM-kill mid-call), `whoami` answers its
/// own pid; an existing marker disables that one-shot fault.
#[cfg(unix)]
const SUPERVISED_SIDECAR: &str = r#"slow="$1"; crash="$2"
while IFS= read -r line; do
  case "$line" in
    *'"method":"validate_scoped"'*)
      if [ ! -e "$slow" ]; then : > "$slow"; sleep 30 </dev/null >/dev/null 2>&1; fi
      printf '%s\n' '{"id":0,"ok":true,"result":{"diagnostics":[]}}' ;;
    *'"method":"classify_compat"'*)
      if [ ! -e "$crash" ]; then : > "$crash"; exit 3; fi
      printf '%s\n' '{"id":0,"ok":true,"result":{"compat":"Identical"}}' ;;
    *'"method":"whoami"'*)
      printf '{"id":0,"ok":true,"result":{"pid":%s}}\n' "$$" ;;
    *)
      printf '%s\n' '{"id":0,"ok":true,"result":null}' ;;
  esac
done"#;

/// A real supervised [`sace_adapter_stdio::StdioAdapter`] over [`SUPERVISED_SIDECAR`], with the
/// one-shot slow validation and / or crash armed.
#[cfg(unix)]
fn spawn_supervised(
    dir: &std::path::Path,
    slow_once: bool,
    crash_once: bool,
) -> sace_adapter_stdio::StdioAdapter {
    let slow = dir.join("slow-once");
    let crash = dir.join("crash-once");
    if !slow_once {
        std::fs::write(&slow, b"").unwrap();
    }
    if !crash_once {
        std::fs::write(&crash, b"").unwrap();
    }
    let (slow, crash) = (slow.to_str().unwrap(), crash.to_str().unwrap());
    sace_adapter_stdio::StdioAdapter::spawn(
        "rust",
        SoundnessMode::StaticSound,
        "sh",
        &["-c", SUPERVISED_SIDECAR, "sidecar", slow, crash],
    )
    .expect("spawn the scripted sidecar")
}

/// `kill -9 pid` (a crash / OOM-kill the supervisor did not cause).
#[cfg(unix)]
fn kill_pid(pid: u32) {
    let status = sace_host::command("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "kill -9 {pid}");
}

/// (c) `kill -9` of the REAL sidecar child while it runs `validate_scoped`: the validation fails
/// closed (one `Error` diagnostic naming the crash, never empty / clean diagnostics), the slot is
/// respawned at `generation + 1` with a fresh child, and later calls (validation, pure AST call,
/// raw RPC) succeed on the new generation without `Broken pipe`.
#[cfg(unix)]
#[test]
fn killing_the_sidecar_mid_validate_fails_closed_and_respawns_the_next_generation() {
    let dir = scratch_dir("kill-mid-validate");
    let adapter = spawn_supervised(&dir, true, false);
    let first_pid = adapter.child_pid().expect("a live child");
    assert_eq!(adapter.generation(), 0);
    let overlay = seed_snapshot();
    let to_check = BTreeSet::from(["alpha".to_owned()]);
    let verdict = std::thread::scope(|scope| {
        let running = scope.spawn(|| adapter.validate_scoped(&overlay, &to_check));
        let slow = dir.join("slow-once");
        wait_until("validate_scoped to reach the sidecar", || slow.exists());
        kill_pid(first_pid);
        running.join().unwrap()
    });
    let diags = verdict.expect_err("a validation killed mid-flight must fail closed, never pass");
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0].symbol_id, "__adapter__");
    for needle in [
        "failed closed",
        "crashed during `validate_scoped`",
        "(generation 0)",
        "respawned as generation 1",
    ] {
        assert!(
            diags[0].message.contains(needle),
            "missing `{needle}`: {}",
            diags[0].message
        );
    }
    assert_eq!(adapter.generation(), 1);
    let respawned_pid = adapter.child_pid().expect("the slot was respawned");
    assert_ne!(respawned_pid, first_pid);
    let again = adapter.validate_scoped(&overlay, &to_check);
    assert!(again.is_ok(), "{again:?}");
    let face = Contract::new("rust", "fn alpha()");
    assert_eq!(
        adapter.classify_compat(&face, &face),
        CompatClass::Identical
    );
    let who = adapter
        .call_raw("whoami", json!({}))
        .expect("no Broken pipe");
    assert_eq!(who["pid"].as_u64(), Some(u64::from(respawned_pid)));
    assert_eq!(adapter.generation(), 1);
    drop(adapter);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pure AST call (`classify_compat`) whose sidecar exits mid-call is transparently retried ONCE
/// on the respawned generation and answers normally.
#[cfg(unix)]
#[test]
fn a_pure_ast_call_that_lost_its_worker_is_retried_once_on_the_next_generation() {
    let dir = scratch_dir("retry-once");
    let adapter = spawn_supervised(&dir, false, true);
    let first_pid = adapter.child_pid().expect("a live child");
    let face = Contract::new("rust", "fn alpha()");
    assert_eq!(
        adapter.classify_compat(&face, &face),
        CompatClass::Identical
    );
    assert_eq!(adapter.generation(), 1);
    assert!(adapter.child_pid().is_some_and(|pid| pid != first_pid));
    drop(adapter);
    let _ = std::fs::remove_dir_all(&dir);
}

/// One planted bug of `models/remote_worker_pool.qnt` (or none: the real protocol).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bug {
    None,
    /// `rwp_bug_no_respawn`: nobody owns a dead child (today's permanent `Broken pipe`).
    NoRespawn,
    /// `rwp_bug_fail_open_on_crash`: an EOF on `validate_scoped` reads as "no diagnostics".
    FailOpenOnCrash,
    /// `rwp_bug_accept_stale_gen`: a reply is matched to whatever the slot runs NOW.
    AcceptStaleGen,
    /// `rwp_bug_dirty_scratch`: the scratch dir is reused without a wipe.
    DirtyScratch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
    Healthy,
    Busy,
    Dead,
    Respawning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobKind {
    /// Pure, idempotent AST extraction.
    Extract,
    /// `validate_scoped`: soundness critical.
    Validate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobState {
    Pending,
    Running,
    Done,
    Pass,
    Fail,
    Error,
}

impl JobState {
    fn terminal(self) -> bool {
        !matches!(self, Self::Pending | Self::Running)
    }
}

/// One worker slot (a supervised sidecar or a remote node).
#[derive(Debug, Clone)]
struct Slot {
    health: Health,
    job: Option<usize>,
    generation: u64,
    /// Snapshot overlay mounted in the private scratch dir (`0` = empty).
    scratch: u32,
    /// Bytes of earlier overlays still in the scratch dir.
    leftover: BTreeSet<u32>,
    replied: bool,
    supervised: bool,
}

impl Slot {
    fn fresh() -> Self {
        Self {
            health: Health::Healthy,
            job: None,
            generation: 0,
            scratch: 0,
            leftover: BTreeSet::new(),
            replied: false,
            supervised: true,
        }
    }

    fn busy_on(&self, job: usize, generation: u64) -> bool {
        self.health == Health::Busy && self.job == Some(job) && self.generation == generation
    }

    /// Wipe the private scratch dir (or, under [`Bug::DirtyScratch`], keep its bytes).
    fn wipe(&mut self, dirty: bool) {
        if !dirty {
            self.leftover.clear();
        } else if self.scratch != 0 {
            self.leftover.insert(self.scratch);
        }
    }
}

#[derive(Debug, Clone)]
struct Job {
    kind: JobKind,
    snap: u32,
    state: JobState,
    slot: usize,
    generation: u64,
    tries: u32,
}

/// A reply on a pipe / socket, tagged with the (slot, generation, job) that produced it.
#[derive(Debug, Clone, Copy)]
struct Reply {
    slot: usize,
    generation: u64,
    job: usize,
    verdict: JobState,
}

const DST_SLOTS: usize = 3;
const DST_JOBS: usize = 6;

/// Fault budget per round (crash / OOM / partition); respawns are unbounded.
const MAX_CRASHES: u32 = 4;

/// Dispatch attempts per job before it fails closed (`Error`), as in Quint's `rwp_real_exhaust`.
const MAX_TRIES: u32 = 2;

/// Ground truth: the only snapshot `validate_scoped` must accept.
const VALID_SNAP: u32 = 1;

/// How often each interesting interleaving was exercised (non-vacuity).
#[derive(Debug, Clone, Copy, Default)]
struct Coverage {
    steps: usize,
    rounds: usize,
    assigned: usize,
    accepted: usize,
    stale_dropped: usize,
    crashes: usize,
    respawns: usize,
    retried: usize,
    failed_closed_errors: usize,
    crash_then_pass: usize,
    invalid_failed_after_crash: usize,
}

impl Coverage {
    fn add(&mut self, o: &Self) {
        self.steps += o.steps;
        self.rounds += o.rounds;
        self.assigned += o.assigned;
        self.accepted += o.accepted;
        self.stale_dropped += o.stale_dropped;
        self.crashes += o.crashes;
        self.respawns += o.respawns;
        self.retried += o.retried;
        self.failed_closed_errors += o.failed_closed_errors;
        self.crash_then_pass += o.crash_then_pass;
        self.invalid_failed_after_crash += o.invalid_failed_after_crash;
    }
}

/// The Model 26 invariant that failed, with the step it failed at.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Violation {
    /// `invFailClosedValidation`
    FailClosedValidation { step: usize, job: usize },
    /// `invNoCrossSnapshotContamination`
    CrossSnapshotContamination { step: usize, slot: usize },
    /// `invNoPermanentWedge`
    PermanentWedge { step: usize, slot: usize },
    /// `invStaleGenRejected`
    StaleGenAccepted { step: usize },
}

/// Executable reference of the supervisor protocol of Model 26: every method is ONE action of
/// `models/remote_worker_pool.qnt`.
struct Pool {
    bug: Bug,
    slots: Vec<Slot>,
    jobs: Vec<Job>,
    replies: Vec<Reply>,
    crashes: u32,
    /// Ghost: accepted replies whose generation differs from the slot's.
    stale_accepts: u32,
}

impl Pool {
    fn new(bug: Bug, rng: &mut SplitMix64) -> Self {
        let jobs = (0..DST_JOBS)
            .map(|_| Job {
                kind: if rng.gen_range(3) == 0 {
                    JobKind::Extract
                } else {
                    JobKind::Validate
                },
                snap: 1 + u32::try_from(rng.gen_range(3)).unwrap_or(0),
                state: JobState::Pending,
                slot: 0,
                generation: 0,
                tries: 0,
            })
            .collect();
        Self {
            bug,
            slots: vec![Slot::fresh(); DST_SLOTS],
            jobs,
            replies: Vec::new(),
            crashes: 0,
            stale_accepts: 0,
        }
    }

    /// The only correct answer for `job` (computed on its exact clean overlay).
    fn truth(&self, job: usize) -> JobState {
        let job = &self.jobs[job];
        match job.kind {
            JobKind::Extract => JobState::Done,
            JobKind::Validate if job.snap == VALID_SNAP => JobState::Pass,
            JobKind::Validate => JobState::Fail,
        }
    }

    fn quiescent(&self) -> bool {
        self.replies.is_empty() && self.jobs.iter().all(|j| j.state.terminal())
    }

    /// `assignJob`: wipe the slot's private scratch and mount exactly the job's overlay.
    fn assign(&mut self, j: usize, s: usize, cov: &mut Coverage) -> bool {
        let job = &self.jobs[j];
        if job.state != JobState::Pending
            || job.tries >= MAX_TRIES
            || self.slots[s].health != Health::Healthy
        {
            return false;
        }
        let snap = job.snap;
        let slot = &mut self.slots[s];
        slot.wipe(self.bug == Bug::DirtyScratch);
        slot.health = Health::Busy;
        slot.job = Some(j);
        slot.scratch = snap;
        slot.replied = false;
        let generation = slot.generation;
        let job = &mut self.jobs[j];
        job.state = JobState::Running;
        job.slot = s;
        job.generation = generation;
        job.tries += 1;
        cov.assigned += 1;
        true
    }

    /// `workerExecute`: answer from the scratch dir, tagged with the slot's generation.
    fn execute(&mut self, s: usize) -> bool {
        let slot = &self.slots[s];
        let Some(j) = slot
            .job
            .filter(|_| slot.health == Health::Busy && !slot.replied)
        else {
            return false;
        };
        let verdict = match self.jobs[j].kind {
            JobKind::Extract => JobState::Done,
            JobKind::Validate
                if slot.scratch == VALID_SNAP || slot.leftover.contains(&VALID_SNAP) =>
            {
                JobState::Pass
            }
            JobKind::Validate => JobState::Fail,
        };
        let generation = slot.generation;
        self.replies.push(Reply {
            slot: s,
            generation,
            job: j,
            verdict,
        });
        self.slots[s].replied = true;
        true
    }

    /// `receiveReply`: accept only a reply tagged with the slot's CURRENT generation and job.
    fn receive(&mut self, idx: usize, cov: &mut Coverage) {
        let reply = self.replies.swap_remove(idx);
        let slot = &self.slots[reply.slot];
        let job = &self.jobs[reply.job];
        let fresh = slot.busy_on(reply.job, reply.generation)
            && job.state == JobState::Running
            && job.slot == reply.slot
            && job.generation == reply.generation;
        let running_now = slot
            .job
            .filter(|&j| slot.health == Health::Busy && self.jobs[j].state == JobState::Running);
        let target = if fresh {
            Some(reply.job)
        } else if self.bug == Bug::AcceptStaleGen {
            running_now
        } else {
            None
        };
        let mismatch = reply.generation != slot.generation;
        let Some(target) = target else {
            if mismatch {
                cov.stale_dropped += 1;
            }
            return;
        };
        if mismatch {
            self.stale_accepts += 1;
        }
        self.jobs[target].state = reply.verdict;
        let slot = &mut self.slots[reply.slot];
        slot.health = Health::Healthy;
        slot.job = None;
        slot.replied = false;
        cov.accepted += 1;
        let job = &self.jobs[target];
        if job.tries >= 2 && job.generation > 0 && job.state == JobState::Pass {
            cov.crash_then_pass += 1;
        }
        if job.tries >= 2
            && job.kind == JobKind::Validate
            && job.snap != VALID_SNAP
            && job.state == JobState::Fail
        {
            cov.invalid_failed_after_crash += 1;
        }
    }
}

impl Pool {
    /// `workerCrashOrOom`: the supervisor sees `BrokenPipe` / EOF; in-flight replies stay in
    /// flight and the scratch bytes stay on disk.
    fn crash(&mut self, s: usize, cov: &mut Coverage) -> bool {
        let supervised = self.bug != Bug::NoRespawn;
        let slot = &mut self.slots[s];
        if self.crashes >= MAX_CRASHES || !matches!(slot.health, Health::Healthy | Health::Busy) {
            return false;
        }
        slot.health = Health::Dead;
        slot.job = None;
        slot.replied = false;
        slot.supervised = supervised;
        self.crashes += 1;
        cov.crashes += 1;
        true
    }

    /// `respawnWorker`: a fresh generation with a clean, empty scratch.
    fn respawn(&mut self, s: usize, cov: &mut Coverage) -> bool {
        let dirty = self.bug == Bug::DirtyScratch;
        let slot = &mut self.slots[s];
        if slot.health != Health::Dead || !slot.supervised {
            return false;
        }
        slot.wipe(dirty);
        slot.health = Health::Respawning;
        slot.job = None;
        slot.generation += 1;
        slot.scratch = 0;
        slot.replied = false;
        cov.respawns += 1;
        true
    }

    /// `workerReady`
    fn ready(&mut self, s: usize) -> bool {
        let slot = &mut self.slots[s];
        if slot.health != Health::Respawning {
            return false;
        }
        slot.health = Health::Healthy;
        true
    }

    /// `reassignOrFailClosed`: a Running job that lost its (slot, generation) is re-queued while
    /// it has tries left, else it fails closed. Never a verdict synthesized from an EOF.
    fn reassign(&mut self, j: usize, cov: &mut Coverage) -> bool {
        let job = &self.jobs[j];
        if job.state != JobState::Running || self.slots[job.slot].busy_on(j, job.generation) {
            return false;
        }
        let next = if self.bug == Bug::FailOpenOnCrash && job.kind == JobKind::Validate {
            JobState::Pass
        } else if job.tries < MAX_TRIES {
            cov.retried += 1;
            JobState::Pending
        } else {
            cov.failed_closed_errors += 1;
            if job.kind == JobKind::Validate && job.snap != VALID_SNAP {
                cov.invalid_failed_after_crash += 1;
            }
            JobState::Error
        };
        self.jobs[j].state = next;
        true
    }

    /// One scheduler step: a random enabled action (up to 16 picks).
    fn step(&mut self, rng: &mut SplitMix64, cov: &mut Coverage) {
        for _ in 0..16 {
            let s = rng.gen_range(DST_SLOTS);
            let j = rng.gen_range(DST_JOBS);
            let applied = match rng.gen_range(8) {
                0 => self.assign(j, s, cov),
                1 => self.execute(s),
                2 | 3 if !self.replies.is_empty() => {
                    let idx = rng.gen_range(self.replies.len());
                    self.receive(idx, cov);
                    true
                }
                4 => self.crash(s, cov),
                5 => self.respawn(s, cov),
                6 => self.ready(s),
                7 => self.reassign(j, cov),
                _ => false,
            };
            if applied {
                return;
            }
        }
    }

    /// Every invariant of Model 26, checked after every step.
    fn check(&self, step: usize) -> Result<(), Violation> {
        if let Some(job) = self.jobs.iter().position(|j| {
            j.kind == JobKind::Validate && j.snap != VALID_SNAP && j.state == JobState::Pass
        }) {
            return Err(Violation::FailClosedValidation { step, job });
        }
        for (s, slot) in self.slots.iter().enumerate() {
            let mounted = slot.job.map(|j| self.jobs[j].snap);
            if slot.health == Health::Busy
                && (mounted != Some(slot.scratch) || !slot.leftover.is_empty())
            {
                return Err(Violation::CrossSnapshotContamination { step, slot: s });
            }
        }
        if let Some(r) = self.replies.iter().find(|r| r.verdict != self.truth(r.job)) {
            return Err(Violation::CrossSnapshotContamination { step, slot: r.slot });
        }
        for (s, slot) in self.slots.iter().enumerate() {
            let wedged = (slot.health == Health::Dead && !slot.supervised)
                || (slot.health == Health::Respawning
                    && (slot.generation == 0 || slot.scratch != 0 || !slot.leftover.is_empty()));
            if wedged {
                return Err(Violation::PermanentWedge { step, slot: s });
            }
        }
        if self.stale_accepts > 0 {
            return Err(Violation::StaleGenAccepted { step });
        }
        Ok(())
    }
}

const SEEDS: u64 = 64;
const STEPS: usize = 2_000;

/// Run one seeded schedule (a fresh round of jobs whenever the pool is quiescent);
/// `Err` = the first invariant violation.
fn run_schedule(seed: u64, steps: usize, bug: Bug) -> Result<Coverage, Violation> {
    let mut rng = SplitMix64::new(0x5ace_0100 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut pool = Pool::new(bug, &mut rng);
    let mut cov = Coverage::default();
    for step in 0..steps {
        cov.steps += 1;
        if pool.quiescent() {
            pool = Pool::new(bug, &mut rng);
            cov.rounds += 1;
        }
        pool.step(&mut rng, &mut cov);
        pool.check(step)?;
    }
    Ok(cov)
}

/// The first violation of planted `bug` (over the fixed seeds) that `target` recognizes.
fn caught_by(bug: Bug, target: impl Fn(&Violation) -> bool) -> Violation {
    (0..SEEDS)
        .filter_map(|seed| run_schedule(seed, STEPS, bug).err())
        .find(|v| target(v))
        .unwrap_or_else(|| panic!("planted bug {bug:?} was NOT caught by its target invariant"))
}

/// (d) Model 26 under a seeded DST: every invariant holds after every step of 64 seeds x 2000
/// steps, and every adversarial interleaving actually happened.
#[test]
fn model_26_dst_holds_every_invariant_after_every_step() {
    let mut total = Coverage::default();
    for seed in 0..SEEDS {
        match run_schedule(seed, STEPS, Bug::None) {
            Ok(cov) => total.add(&cov),
            Err(v) => panic!("seed {seed}: invariant violated: {v:?}"),
        }
    }
    println!("Model 26 DST coverage over {SEEDS} seeds x {STEPS} steps: {total:?}");
    assert_eq!(total.steps, usize::try_from(SEEDS).unwrap() * STEPS);
    assert!(total.rounds > 0, "{total:?}");
    assert!(total.accepted > 0, "{total:?}");
    assert!(total.crashes > 0, "no crash / OOM: {total:?}");
    assert!(total.respawns > 0, "no respawn: {total:?}");
    assert!(total.stale_dropped > 0, "no stale reply dropped: {total:?}");
    assert!(total.retried > 0, "no retry after a crash: {total:?}");
    assert!(
        total.failed_closed_errors > 0,
        "no retry exhaustion: {total:?}"
    );
    assert!(total.crash_then_pass > 0, "{total:?}");
    assert!(total.invalid_failed_after_crash > 0, "{total:?}");
}

#[test]
fn model_26_dst_is_deterministic_per_seed() {
    for seed in [0, 7, 63] {
        let a = run_schedule(seed, STEPS, Bug::None).unwrap();
        let b = run_schedule(seed, STEPS, Bug::None).unwrap();
        assert_eq!(
            format!("{a:?}"),
            format!("{b:?}"),
            "seed {seed} replays differently"
        );
    }
}

#[test]
fn planted_bug_no_respawn_is_a_permanent_wedge() {
    let v = caught_by(Bug::NoRespawn, |v| {
        matches!(v, Violation::PermanentWedge { .. })
    });
    println!("no_respawn caught: {v:?}");
}

#[test]
fn planted_bug_fail_open_on_crash_passes_an_invalid_snapshot() {
    let v = caught_by(Bug::FailOpenOnCrash, |v| {
        matches!(v, Violation::FailClosedValidation { .. })
    });
    println!("fail_open_on_crash caught: {v:?}");
}

#[test]
fn planted_bug_accept_stale_gen_is_caught() {
    let v = caught_by(Bug::AcceptStaleGen, |v| {
        matches!(
            v,
            Violation::StaleGenAccepted { .. } | Violation::FailClosedValidation { .. }
        )
    });
    println!("accept_stale_gen caught: {v:?}");
}

#[test]
fn planted_bug_dirty_scratch_contaminates_a_later_job() {
    let v = caught_by(Bug::DirtyScratch, |v| {
        matches!(v, Violation::CrossSnapshotContamination { .. })
    });
    println!("dirty_scratch caught: {v:?}");
}

/// Counters of one real-sidecar chaos schedule: (kills, failed-closed validations, pure calls
/// transparently retried, raw calls refused after a kill).
#[cfg(unix)]
type ChaosCounts = (usize, usize, usize, usize);

/// One seeded `kill -9` chaos schedule against a REAL supervised sidecar, checking after every
/// step that a validation that lost its worker never passes (`invFailClosedValidation`), only
/// the CURRENT generation's child ever answers (`invStaleGenRejected`), generations advance by
/// exactly one per crash, and the slot always recovers a live child (`invNoPermanentWedge`).
#[cfg(unix)]
fn chaos_schedule(seed: u64, steps: usize) -> ChaosCounts {
    let dir = scratch_dir(&format!("chaos-{seed}"));
    let adapter = spawn_supervised(&dir, false, false);
    let mut rng = SplitMix64::new(0x5ace_0100_c4a0 ^ seed);
    let overlay = seed_snapshot();
    let to_check = BTreeSet::from(["alpha".to_owned()]);
    let face = Contract::new("rust", "fn alpha()");
    let (mut expected_generation, mut dead) = (0_u64, false);
    let mut counts: ChaosCounts = (0, 0, 0, 0);
    for step in 0..steps {
        let action = rng.gen_range(4);
        match action {
            0 if !dead => {
                kill_pid(adapter.child_pid().expect("a live child"));
                dead = true;
                counts.0 += 1;
            }
            1 => {
                let verdict = adapter.validate_scoped(&overlay, &to_check);
                if dead {
                    assert!(
                        verdict.is_err(),
                        "seed {seed} step {step}: a crashed validation passed"
                    );
                    counts.1 += 1;
                } else {
                    assert!(verdict.is_ok(), "seed {seed} step {step}: {verdict:?}");
                }
            }
            2 => {
                let compat = adapter.classify_compat(&face, &face);
                assert_eq!(compat, CompatClass::Identical, "seed {seed} step {step}");
                if dead {
                    counts.2 += 1;
                }
            }
            3 => {
                let who = adapter.call_raw("whoami", json!({}));
                if dead {
                    assert!(
                        who.is_err(),
                        "seed {seed} step {step}: a dead child answered"
                    );
                    counts.3 += 1;
                } else {
                    let pid = who.expect("a live child answers")["pid"].as_u64();
                    assert_eq!(
                        pid,
                        adapter.child_pid().map(u64::from),
                        "seed {seed} step {step}"
                    );
                }
            }
            _ => {}
        }
        if dead && action != 0 {
            expected_generation += 1;
            dead = false;
        }
        assert_eq!(
            adapter.generation(),
            expected_generation,
            "seed {seed} step {step}"
        );
        assert!(
            dead || adapter.child_pid().is_some(),
            "seed {seed} step {step}: wedged"
        );
    }
    drop(adapter);
    let _ = std::fs::remove_dir_all(&dir);
    counts
}

/// (d, real sidecar) Seeded `kill -9` chaos against a REAL supervised `StdioAdapter` keeps the
/// Model 26 invariants, and every recovery path (validation failed closed, pure call retried,
/// raw call refused) is exercised.
#[cfg(unix)]
#[test]
fn seeded_kill_chaos_on_a_real_sidecar_keeps_model_26_invariants() {
    let mut total: ChaosCounts = (0, 0, 0, 0);
    for seed in 0..4 {
        let counts = chaos_schedule(seed, 40);
        total.0 += counts.0;
        total.1 += counts.1;
        total.2 += counts.2;
        total.3 += counts.3;
    }
    println!("real-sidecar chaos (kills, failed closed, retried, refused): {total:?}");
    assert!(total.0 > 0, "no kill: {total:?}");
    assert!(total.1 > 0, "no failed-closed validation: {total:?}");
    assert!(total.2 > 0, "no transparent retry: {total:?}");
    assert!(total.3 > 0, "no refused raw call: {total:?}");
}
