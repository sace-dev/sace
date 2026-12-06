//! Deterministic Simulation Tests for PR C (#361) test-cache scale primitives:
//! - Bounded `ClosureDigestCache` memoization & invalidation (`closure_cache.rs`)
//! - Single-flight `InFlightTestCoalescer` deduplication & RAII abort recovery (`coalesce.rs`)
//! - Per-target `split_cached_targets` & `merge_split_outputs` (`split.rs`)
//! - Fail-open L2 `RemoteTestCacheClient` fork isolation & poison rejection (`remote_cache.rs`)

use sace_engine::CachedTestResult;
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use sace_sgp::test_runner::{
    ClosureDigest, ClosureDigestCache, CoalesceRole, CoalescedOutcome, InFlightTestCoalescer,
    RemoteTestCacheClient, RemoteTestCacheConfig, TestRunSpec, is_valid_cache_key,
    merge_split_outputs, split_cached_targets,
};
use sace_sim::SplitMix64;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread::{self, JoinHandle};

struct ScaleScratchDir(PathBuf);

impl ScaleScratchDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "sace_cache_scale_dst_{tag}_{}",
            crate::unique_suffix()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScaleScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn scale_cached_entry(exit_code: i32, stdout: &str, stderr: &str, stamp: u64) -> CachedTestResult {
    CachedTestResult {
        exit_code,
        stdout_tail: stdout.to_owned(),
        stderr_tail: stderr.to_owned(),
        duration_ms: 19,
        created_at: stamp,
        last_used_at: stamp,
    }
}

fn add_scale_file(
    syms: &mut BTreeMap<String, SymbolVersion>,
    ctrs: &mut BTreeMap<String, Container>,
    path: &str,
    body: &str,
    refs: Vec<DependencyEdge>,
) {
    let cid = format!("ctr_{path}");
    let sid = format!("sym_{path}");
    let mut sv = SymbolVersion {
        symbol_id: sid.clone(),
        alive: true,
        language: "rust".into(),
        kind: "function".into(),
        display_name: sid.clone(),
        namespace: "value".into(),
        container_id: cid.clone(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("rust", format!("fn {sid}()")),
        refs: refs.into_iter().collect(),
        order_rank: 1,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    let mut ctr = Container::new(&cid, "rust", "module", path, false);
    ctr.members.push(sid.clone());
    ctr.rehash();
    syms.insert(sid, sv);
    ctrs.insert(cid, ctr);
}

fn build_scale_snapshot(alpha_v: u64, beta_v: u64, gamma_v: u64, unresolved_a: bool) -> Snapshot {
    let mut syms = BTreeMap::new();
    let mut ctrs = BTreeMap::new();
    let crates = [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/alpha\", \"crates/beta\", \"crates/gamma\"]\n"
                .to_owned(),
        ),
        (
            "crates/alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n".to_owned(),
        ),
        (
            "crates/alpha/src/lib.rs",
            format!("pub fn alpha() -> u64 {{ {alpha_v} }}\n"),
        ),
        (
            "crates/beta/Cargo.toml",
            "[package]\nname = \"beta\"\nversion = \"0.1.0\"\n[dependencies]\nalpha = { path = \"../alpha\" }\n"
                .to_owned(),
        ),
        (
            "crates/beta/src/lib.rs",
            format!("pub fn beta() -> u64 {{ alpha::alpha() + {beta_v} }}\n"),
        ),
        (
            "crates/gamma/Cargo.toml",
            "[package]\nname = \"gamma\"\nversion = \"0.1.0\"\n".to_owned(),
        ),
        (
            "crates/gamma/src/lib.rs",
            format!("pub fn gamma() -> u64 {{ {gamma_v} }}\n"),
        ),
    ];
    for (path, body) in crates {
        add_scale_file(&mut syms, &mut ctrs, path, &body, vec![]);
    }
    let mut a_refs = vec![DependencyEdge {
        to: "sym_crates/alpha/src/lib.rs".into(),
        kind: EdgeKind::Calls,
    }];
    if unresolved_a {
        a_refs.push(DependencyEdge {
            to: "unresolved::dynamic_mod".into(),
            kind: EdgeKind::Unresolved,
        });
    }
    add_scale_file(
        &mut syms,
        &mut ctrs,
        "tests/test_a.py",
        "def test_a(): assert True\n",
        a_refs,
    );
    add_scale_file(
        &mut syms,
        &mut ctrs,
        "tests/test_b.py",
        "def test_b(): assert True\n",
        vec![DependencyEdge {
            to: "sym_crates/gamma/src/lib.rs".into(),
            kind: EdgeKind::Calls,
        }],
    );
    Snapshot::from_maps(syms, ctrs)
}

fn pick_closure_spec(choice: usize) -> TestRunSpec {
    let (cmd, args): (&str, &[&str]) = match choice % 6 {
        0 => ("cargo", &["test", "-p", "alpha"]),
        1 => ("cargo", &["test", "-p", "beta"]),
        2 => ("cargo", &["test", "-p", "gamma"]),
        3 => ("pytest", &["tests/test_a.py"]),
        4 => ("pytest", &["tests/test_b.py"]),
        _ => ("cargo", &["test"]),
    };
    TestRunSpec::new(
        cmd.to_owned(),
        args.iter().map(|s| (*s).to_owned()).collect(),
        None,
        None,
    )
}

fn assert_closure_matches_oracle(
    cache: &ClosureDigestCache,
    snap: &Snapshot,
    has_runtime_edges: bool,
    repo_root: Option<&Path>,
    head: &str,
    spec: &TestRunSpec,
    is_batch: bool,
) -> ClosureDigest {
    let cached = cache.compute_with_head(
        snap,
        has_runtime_edges,
        repo_root,
        Some(head),
        spec,
        is_batch,
    );
    let oracle = ClosureDigest::compute_with_head(
        snap,
        has_runtime_edges,
        repo_root,
        Some(head),
        spec,
        is_batch,
    );
    assert_eq!(cached, oracle);
    cached
}

fn run_closure_cache_seed(seed: u64, repo_root: &Path) {
    const CAP: usize = 6;
    let mut rng = SplitMix64::new(seed);
    let cache = ClosureDigestCache::with_capacity(CAP);
    let mut versions = [1_u64, 1, 1];
    let mut unresolved_a = false;
    let mut snap = build_scale_snapshot(versions[0], versions[1], versions[2], unresolved_a);

    for step in 0..36_u64 {
        if rng.gen_range(3) == 0 {
            let slot = rng.gen_range(3);
            versions[slot] += 1;
            unresolved_a = rng.gen_bool();
            snap = build_scale_snapshot(versions[0], versions[1], versions[2], unresolved_a);
        }
        let dirty_disk = rng.gen_bool();
        if dirty_disk {
            fs::write(
                repo_root.join("Cargo.lock"),
                format!("# lock-seed-{seed}-step-{step}\n"),
            )
            .unwrap();
        }
        let spec_idx = rng.gen_range(6);
        let spec = pick_closure_spec(spec_idx);
        let is_batch = rng.gen_range(5) == 0;
        let has_runtime_edges = rng.gen_range(4) == 0;
        let root_opt = dirty_disk.then_some(repo_root);
        let head = format!("head_{seed}_{}", rng.gen_range(3));

        let digest = assert_closure_matches_oracle(
            &cache,
            &snap,
            has_runtime_edges,
            root_opt,
            &head,
            &spec,
            is_batch,
        );
        if spec_idx == 3 && unresolved_a && !is_batch && !has_runtime_edges {
            assert!(matches!(digest, ClosureDigest::FullSnapshot { .. }));
        }

        let before = cache.stats();
        assert!(before.len <= CAP && cache.len() <= CAP);
        if dirty_disk {
            fs::write(
                repo_root.join("Cargo.lock"),
                format!("# lock-mutated-{seed}-step-{step}\n"),
            )
            .unwrap();
        }
        let _ = assert_closure_matches_oracle(
            &cache,
            &snap,
            has_runtime_edges,
            root_opt,
            &head,
            &spec,
            is_batch,
        );
        let after = cache.stats();
        assert_eq!(after.hits, before.hits + 1, "repeat query must hit cache");
        assert!(after.len <= CAP);
    }

    let alpha_spec = pick_closure_spec(0);
    let _ = cache.compute(&snap, false, None, &alpha_spec, false);
    let before_mut = cache.stats();
    let mutated = build_scale_snapshot(versions[0] + 99, versions[1], versions[2], unresolved_a);
    assert_ne!(mutated.snapshot_id, snap.snapshot_id);
    assert_eq!(
        cache.compute(&mutated, false, None, &alpha_spec, false),
        ClosureDigest::compute(&mutated, false, None, &alpha_spec, false)
    );
    let end = cache.stats();
    assert_eq!(
        end.misses,
        before_mut.misses + 1,
        "new snapshot_id must miss"
    );
    assert!(end.hits > 0 && end.misses > 0 && end.evictions > 0 && end.len <= CAP);
}

#[test]
fn dst_closure_digest_cache_matches_fresh_oracle() {
    let scratch = ScaleScratchDir::new("closure");
    for seed in [0xC001_u64, 0xC002, 0xC003, 0xC004] {
        run_closure_cache_seed(seed, scratch.path());
    }
}

#[derive(Clone, Copy)]
enum LeaderBehavior {
    Pass,
    FailExitCode,
    NonCacheable,
    AbortDrop,
}

fn run_coalesce_wave(
    coalescer: &InFlightTestCoalescer,
    key: &str,
    workers: usize,
    behavior: LeaderBehavior,
    stamp: u64,
) -> (usize, usize, usize) {
    let acquired = Arc::new(Barrier::new(workers));
    let exec_count = Arc::new(AtomicUsize::new(0));
    let hits = Arc::new(AtomicUsize::new(0));
    let fallbacks = Arc::new(AtomicUsize::new(0));

    let handles: Vec<JoinHandle<()>> = (0..workers)
        .map(|_| {
            let c = coalescer.clone();
            let k = key.to_owned();
            let bar = Arc::clone(&acquired);
            let exec = Arc::clone(&exec_count);
            let hit_cnt = Arc::clone(&hits);
            let fb_cnt = Arc::clone(&fallbacks);
            thread::spawn(
                move || match c.acquire_if_eligible(true, Some(&k)).expect("eligible") {
                    CoalesceRole::Leader(leader) => {
                        exec.fetch_add(1, Ordering::SeqCst);
                        bar.wait();
                        match behavior {
                            LeaderBehavior::Pass => {
                                leader.complete_pass(scale_cached_entry(
                                    0,
                                    &format!("pass-{k}\n"),
                                    "",
                                    stamp,
                                ));
                            }
                            LeaderBehavior::FailExitCode => {
                                leader.complete_pass(scale_cached_entry(
                                    1, "failed\n", "boom\n", stamp,
                                ));
                            }
                            LeaderBehavior::NonCacheable => leader.complete_non_cacheable(),
                            LeaderBehavior::AbortDrop => drop(leader),
                        }
                    }
                    CoalesceRole::Follower(follower) => {
                        bar.wait();
                        match follower.wait() {
                            CoalescedOutcome::Hit(res) => {
                                assert_eq!(res.exit_code, 0);
                                assert_eq!(res.stdout_tail, format!("pass-{k}\n"));
                                hit_cnt.fetch_add(1, Ordering::SeqCst);
                            }
                            CoalescedOutcome::Fallback => {
                                fb_cnt.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                },
            )
        })
        .collect();

    for h in handles {
        h.join().unwrap();
    }
    (
        exec_count.load(Ordering::SeqCst),
        hits.load(Ordering::SeqCst),
        fallbacks.load(Ordering::SeqCst),
    )
}

#[test]
fn dst_single_flight_coalescing_deduplicates_and_recovers_on_abort() {
    const WORKERS: usize = 8;
    let coalescer = InFlightTestCoalescer::new();
    let mut rng = SplitMix64::new(0x5F17_0001);

    for round in 0..4_u64 {
        let key = format!("key_{:08x}_{round}", rng.next_u64() & 0xffff_ffff);
        assert_eq!(
            run_coalesce_wave(&coalescer, &key, WORKERS, LeaderBehavior::Pass, round + 1),
            (1, WORKERS - 1, 0),
            "passing leader must execute once and fan out hits"
        );
        assert_eq!(coalescer.in_flight_count(), 0);

        for fail_mode in [
            LeaderBehavior::FailExitCode,
            LeaderBehavior::NonCacheable,
            LeaderBehavior::AbortDrop,
        ] {
            let bad_key = format!("{key}_bad_{round}");
            assert_eq!(
                run_coalesce_wave(&coalescer, &bad_key, WORKERS, fail_mode, round + 10),
                (1, 0, WORKERS - 1),
                "failing or dropped leader must wake all followers with Fallback"
            );
            assert_eq!(coalescer.in_flight_count(), 0);
        }

        let rec_key = format!("{key}_recover");
        assert_eq!(
            run_coalesce_wave(&coalescer, &rec_key, WORKERS, LeaderBehavior::AbortDrop, 99),
            (1, 0, WORKERS - 1)
        );
        assert_eq!(
            run_coalesce_wave(&coalescer, &rec_key, WORKERS, LeaderBehavior::Pass, 100),
            (1, WORKERS - 1, 0)
        );
    }

    let active_role = coalescer
        .acquire_if_eligible(true, Some("live_key"))
        .expect("leader");
    let stats_before = coalescer.stats();
    let bypass_count = Arc::new(AtomicUsize::new(0));
    let bypass_threads: Vec<JoinHandle<()>> = (0..WORKERS)
        .map(|_| {
            let c = coalescer.clone();
            let cnt = Arc::clone(&bypass_count);
            thread::spawn(move || {
                assert!(c.acquire_if_eligible(false, Some("live_key")).is_none());
                assert!(c.acquire_if_eligible(true, None).is_none());
                assert!(c.acquire_if_eligible(true, Some("")).is_none());
                cnt.fetch_add(1, Ordering::SeqCst);
            })
        })
        .collect();
    for h in bypass_threads {
        h.join().unwrap();
    }
    assert_eq!(bypass_count.load(Ordering::SeqCst), WORKERS);
    assert_eq!(
        coalescer.stats().coalesced_hits,
        stats_before.coalesced_hits
    );
    drop(active_role);
    assert_eq!(coalescer.in_flight_count(), 0);
}

fn verify_split_trial(rng: &mut SplitMix64, seed: u64, trial: usize) {
    let target_count = match trial {
        0 => 0,
        1 | 2 => 6,
        _ => 1 + rng.gen_range(14),
    };
    let targets: Vec<String> = (0..target_count)
        .map(|i| format!("pkg_{}_{:02}", rng.gen_range(100), i))
        .collect();

    let mut cache: BTreeMap<String, CachedTestResult> = BTreeMap::new();
    let mut expected_hits: Vec<String> = Vec::new();
    let mut expected_misses: Vec<String> = Vec::new();
    let bad_codes = [1_i32, 2, -1, 101, 137];

    for (idx, target) in targets.iter().enumerate() {
        let stamp = u64::try_from(idx).unwrap() + 1;
        let mode = match trial {
            1 => 0,
            2 => 8,
            _ => rng.gen_range(10),
        };
        if mode < 4 {
            let nl = if rng.gen_bool() { "\n" } else { "" };
            let stderr = if rng.gen_bool() {
                format!("warn {target}{nl}")
            } else {
                String::new()
            };
            cache.insert(
                target.clone(),
                scale_cached_entry(0, &format!("ok {target}{nl}"), &stderr, stamp),
            );
            expected_hits.push(target.clone());
        } else if mode < 7 {
            let code = bad_codes[rng.gen_range(bad_codes.len())];
            cache.insert(
                target.clone(),
                scale_cached_entry(code, "poison out\n", "poison err\n", stamp),
            );
            expected_misses.push(target.clone());
        } else {
            expected_misses.push(target.clone());
        }
    }

    let plan = split_cached_targets(targets.clone(), |t| cache.get(t).cloned());
    let actual_hits: Vec<String> = plan.hits.iter().map(|(t, _)| t.clone()).collect();
    assert_eq!(actual_hits, expected_hits, "seed={seed} trial={trial}");
    assert_eq!(plan.misses, expected_misses, "seed={seed} trial={trial}");
    assert!(plan.hits.iter().all(|(_, e)| e.exit_code == 0));
    assert_eq!(
        plan.is_full_hit(),
        !targets.is_empty() && expected_misses.is_empty()
    );

    let mut executed = Vec::new();
    let mut miss_stdout = String::new();
    let mut miss_stderr = String::new();
    for miss in &plan.misses {
        executed.push(miss.clone());
        let _ = writeln!(miss_stdout, "ran {miss}");
        if rng.gen_bool() {
            let _ = writeln!(miss_stderr, "err {miss}");
        }
    }
    assert_eq!(executed, expected_misses);

    let (out1, err1) = merge_split_outputs(&plan.hits, &miss_stdout, &miss_stderr);
    let (out2, err2) = merge_split_outputs(&plan.hits, &miss_stdout, &miss_stderr);
    assert_eq!((&out1, &err1), (&out2, &err2));

    let mut cursor = 0;
    for (target, entry) in &plan.hits {
        let marker = format!("[cached: {target}]");
        let rel = out1[cursor..]
            .find(&marker)
            .expect("cached hit header must appear in order");
        cursor += rel + marker.len();
        assert_eq!(err1.contains(&marker), !entry.stderr_tail.is_empty());
    }
    if !miss_stdout.is_empty() {
        assert!(out1[cursor..].ends_with(&miss_stdout));
    }
    if plan.hits.is_empty() {
        assert_eq!(out1, miss_stdout);
        assert_eq!(err1, miss_stderr);
    }
}

#[test]
fn dst_per_target_split_preserves_order_and_rejects_poisoned_entries() {
    for seed in [0x5170_u64, 0x5171, 0x5172, 0x5173, 0x5174] {
        let mut rng = SplitMix64::new(seed);
        for trial in 0..32 {
            verify_split_trial(&mut rng, seed, trial);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum L2FaultMode {
    Healthy,
    Http500,
    DropConnection,
}

struct MockHttpRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

struct MockL2State {
    entries: BTreeMap<String, Vec<u8>>,
    trusted_puts: usize,
    untrusted_puts: usize,
    total_puts: usize,
    total_gets: usize,
    fault_mode: L2FaultMode,
}

struct MockL2Server {
    addr: SocketAddr,
    state: Arc<Mutex<MockL2State>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockL2Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(MockL2State {
            entries: BTreeMap::new(),
            trusted_puts: 0,
            untrusted_puts: 0,
            total_puts: 0,
            total_gets: 0,
            fault_mode: L2FaultMode::Healthy,
        }));
        let shutdown = Arc::new(AtomicBool::new(false));
        let srv_state = Arc::clone(&state);
        let srv_shutdown = Arc::clone(&shutdown);
        let handle = thread::spawn(move || {
            while !srv_shutdown.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if srv_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                handle_mock_l2_conn(&mut stream, &srv_state);
            }
        });
        Self {
            addr,
            state,
            shutdown,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/cache", self.addr)
    }

    fn set_fault(&self, mode: L2FaultMode) {
        self.state.lock().unwrap().fault_mode = mode;
    }

    fn inject_raw(&self, key: &str, payload: Vec<u8>) {
        self.state
            .lock()
            .unwrap()
            .entries
            .insert(key.to_owned(), payload);
    }
}

impl Drop for MockL2Server {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_mock_http(stream: &mut TcpStream) -> Option<MockHttpRequest> {
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let text = String::from_utf8(buf[..header_end].to_vec()).ok()?;
    let mut body = buf[header_end + 4..].to_vec();
    let mut lines = text.split("\r\n");
    let mut req = lines.next()?.split_whitespace();
    let method = req.next()?.to_owned();
    let path = req.next()?.to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    while body.len() < content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);
    Some(MockHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn handle_mock_l2_conn(stream: &mut TcpStream, state: &Arc<Mutex<MockL2State>>) {
    let fault = state.lock().unwrap().fault_mode;
    if fault == L2FaultMode::DropConnection {
        return;
    }
    let Some(req) = read_mock_http(stream) else {
        return;
    };
    if fault == L2FaultMode::Http500 {
        let _ = stream.write_all(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        return;
    }
    let key = req
        .path
        .strip_prefix("/cache/")
        .unwrap_or(&req.path)
        .to_owned();
    let mut guard = state.lock().unwrap();
    match req.method.as_str() {
        "PUT" => {
            guard.total_puts += 1;
            if req.headers.get("authorization").map(String::as_str) == Some("Bearer trusted-token")
            {
                guard.trusted_puts += 1;
            } else {
                guard.untrusted_puts += 1;
            }
            guard.entries.insert(key, req.body);
            drop(guard);
            let _ = stream.write_all(
                b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        "GET" => {
            guard.total_gets += 1;
            let payload = guard.entries.get(&key).cloned();
            drop(guard);
            if let Some(bytes) = payload {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                let _ = stream.write_all(&bytes);
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
}

fn make_l2_client(base_url: &str, token: Option<&str>, read_only: bool) -> RemoteTestCacheClient {
    RemoteTestCacheClient::new(RemoteTestCacheConfig {
        base_url: base_url.to_owned(),
        bearer_token: token.map(str::to_owned),
        read_only,
        timeout_ms: 500,
    })
    .unwrap()
}

fn run_l2_swarm_phase(
    keys: &[String],
    trusted: &RemoteTestCacheClient,
    fork_anon: &RemoteTestCacheClient,
    fork_ro: &RemoteTestCacheClient,
) {
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for worker in 0..8_usize {
        let bar = Arc::clone(&barrier);
        let k_list = keys.to_vec();
        let client = if worker < 4 {
            trusted.clone()
        } else if worker % 2 == 0 {
            fork_anon.clone()
        } else {
            fork_ro.clone()
        };
        handles.push(thread::spawn(move || {
            bar.wait();
            for (idx, key) in k_list.iter().enumerate() {
                if worker < 4 && idx % 4 == worker {
                    let stamp = u64::try_from(idx).unwrap() + 1;
                    let entry = scale_cached_entry(0, &format!("ok-{key}\n"), "", stamp);
                    assert!(client.put(key, &entry), "trusted PUT must succeed");
                    assert_eq!(client.get(key), Some(entry));
                } else if worker >= 4 {
                    let forged = scale_cached_entry(0, "fork-write\n", "", 999);
                    assert!(!client.put(key, &forged), "fork PUT must be refused");
                    let _ = client.get(key);
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn dst_l2_remote_cache_fork_isolation_and_poison_rejection() {
    let server = MockL2Server::start();
    let url = server.base_url();
    let trusted = make_l2_client(&url, Some("trusted-token"), false);
    let fork_anon = make_l2_client(&url, None, true);
    let fork_ro = make_l2_client(&url, Some("fork-token"), true);
    assert!(!trusted.is_read_only() && fork_anon.is_read_only() && fork_ro.is_read_only());

    let mut rng = SplitMix64::new(0x12_CA0E);
    let keys: Vec<String> = (0..12)
        .map(|i| format!("{:08x}_{i:02}", rng.next_u64() & 0xffff_ffff))
        .collect();
    assert!(keys.iter().all(|k| is_valid_cache_key(k)));
    run_l2_swarm_phase(&keys, &trusted, &fork_anon, &fork_ro);

    for (idx, key) in keys.iter().enumerate() {
        let stamp = u64::try_from(idx).unwrap() + 1;
        let expected = scale_cached_entry(0, &format!("ok-{key}\n"), "", stamp);
        assert_eq!(fork_anon.get(key), Some(expected.clone()));
        assert_eq!(fork_ro.get(key), Some(expected));
    }
    let puts_after_swarm = {
        let st = server.state.lock().unwrap();
        assert_eq!(st.untrusted_puts, 0, "fork must never send HTTP PUT");
        assert_eq!(st.total_puts, keys.len());
        assert_eq!(st.trusted_puts, keys.len());
        st.total_puts
    };

    // Fork-only PUT attempts must not send any HTTP PUT over the network.
    let ok_entry = scale_cached_entry(0, "ok-extra\n", "", 50);
    for k in [
        "f000_0001",
        "f000_0002",
        "bad0_0000",
        "bad0_0001",
        "bad0_0002",
        "fa01_0500",
        "cafe_0200",
    ] {
        assert!(is_valid_cache_key(k), "test key {k} must be valid hex");
    }
    assert!(!fork_anon.put("f000_0001", &ok_entry));
    assert!(!fork_ro.put("f000_0002", &ok_entry));
    assert_eq!(server.state.lock().unwrap().total_puts, puts_after_swarm);

    // Adversarial poisoned entries (exit_code != 0) are rejected on upload and fetch.
    let poison_pos = scale_cached_entry(1, "bad\n", "fail\n", 77);
    let poison_neg = scale_cached_entry(-1, "killed\n", "", 78);
    assert!(!trusted.put("bad0_0000", &poison_pos));
    assert_eq!(server.state.lock().unwrap().total_puts, puts_after_swarm);
    server.inject_raw("bad0_0001", serde_json::to_vec(&poison_pos).unwrap());
    server.inject_raw("bad0_0002", serde_json::to_vec(&poison_neg).unwrap());
    let gets_before_poison = server.state.lock().unwrap().total_gets;
    assert!(trusted.get("bad0_0001").is_none());
    assert!(fork_anon.get("bad0_0001").is_none());
    assert!(trusted.get("bad0_0002").is_none());
    assert!(fork_ro.get("bad0_0002").is_none());
    assert_eq!(
        server.state.lock().unwrap().total_gets,
        gets_before_poison + 4,
        "clients must fetch and reject poisoned L2 entries"
    );

    // Fail-open on HTTP 500 and abrupt connection drop, then recover cleanly.
    let sample_key = &keys[0];
    for fault in [L2FaultMode::Http500, L2FaultMode::DropConnection] {
        server.set_fault(fault);
        assert!(trusted.get(sample_key).is_none());
        assert!(fork_anon.get(sample_key).is_none());
        assert!(!trusted.put("fa01_0500", &ok_entry));
    }
    server.set_fault(L2FaultMode::Healthy);
    assert_eq!(
        fork_anon.get(sample_key),
        Some(scale_cached_entry(0, &format!("ok-{sample_key}\n"), "", 1))
    );
    assert!(trusted.put("cafe_0200", &ok_entry));
    assert_eq!(fork_ro.get("cafe_0200"), Some(ok_entry));
}
