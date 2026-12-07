//! Deterministic simulation tests for Model 41 (`models/branch_policy.qnt`,
//! `proofs/SACE/BranchPolicy.lean`, issue #367): main-first branch creation policy,
//! typed branch reasons, role authorization, and audit completeness.

use sace_adapter_text::TextAdapter;
use sace_engine::policy::{MAIN_FIRST_RULE_ID, evaluate_branch_create};
use sace_engine::{
    CommitEngine, CommitError, GitSyncLanding, LanguageAdapter, MemoryStore, ObjectStore,
    RouterAdapter,
};
use sace_model::{BranchPolicy, BranchReason, CallerPolicyScope, Container, RepoPolicy, Snapshot};
use sace_sgp::{SgpServer, ToolRequest};
use sace_sim::{MockBody, SplitMix64, make_symbol};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};

const MAIN: &str = "main";
const BRANCH_POOL: [&str; 5] = [MAIN, "exp/a", "exp/b", "release/v1", "quarantine/q1"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimRole {
    Read,
    Commit,
    Admin,
}

#[derive(Debug, Clone)]
struct AuditRecord {
    creator_role: SimRole,
    reason: Option<BranchReason>,
    policy_at_creation: BranchPolicy,
}

#[derive(Default)]
struct Coverage {
    admin_default_none: usize,
    agent_allowed_create: usize,
    admin_required_reason: usize,
    admin_empty_allowed_set: usize,
    deleted_non_main: usize,
    denied_main_delete: usize,
    denied_agent_default: usize,
    denied_missing_reason: usize,
    denied_disallowed_reason: usize,
}

struct SimState<S> {
    store: S,
    policy: BranchPolicy,
    audit: BTreeMap<String, AuditRecord>,
    allow_agent_ever_enabled: bool,
}

impl<S: ObjectStore> SimState<S> {
    fn new(store: S, policy: BranchPolicy) -> Self {
        let allow_agent_ever_enabled = policy.allow_agent_create;
        Self {
            store,
            policy,
            audit: BTreeMap::new(),
            allow_agent_ever_enabled,
        }
    }

    fn assert_invariants(&self, ctx: &str) {
        let refs: BTreeSet<String> = self.store.list_refs().into_keys().collect();
        assert!(refs.contains(MAIN), "{ctx}: InvMainProtected violated");
        let expected_audited: BTreeSet<String> = refs
            .iter()
            .filter(|r| r.as_str() != MAIN)
            .cloned()
            .collect();
        let actual_audited: BTreeSet<String> = self.audit.keys().cloned().collect();
        assert_eq!(
            actual_audited, expected_audited,
            "{ctx}: InvAuditComplete violated"
        );
        for (branch, rec) in &self.audit {
            assert_ne!(
                rec.creator_role,
                SimRole::Read,
                "{ctx}: InvReadNeverCreates violated on {branch}"
            );
            if !self.allow_agent_ever_enabled {
                assert_ne!(
                    rec.creator_role,
                    SimRole::Commit,
                    "{ctx}: InvNoDefaultAgentBranch violated on {branch}"
                );
            }
            if rec.creator_role == SimRole::Commit {
                let r = rec
                    .reason
                    .expect("InvAgentBranchHasAllowedReason: Commit branch missing reason");
                assert!(
                    rec.policy_at_creation.allowed_reasons.contains(&r),
                    "{ctx}: InvAgentBranchHasAllowedReason: {r:?} not in {:?}",
                    rec.policy_at_creation.allowed_reasons
                );
            }
            if rec.creator_role == SimRole::Admin && rec.policy_at_creation.require_reason_for_admin
            {
                let r = rec
                    .reason
                    .expect("InvAdminReasonWhenRequired: Admin branch missing required reason");
                assert!(
                    rec.policy_at_creation.allowed_reasons.contains(&r),
                    "{ctx}: InvAdminReasonWhenRequired: {r:?} not in {:?}",
                    rec.policy_at_creation.allowed_reasons
                );
            }
        }
    }

    fn try_create_branch(
        &mut self,
        ctx: &str,
        role: SimRole,
        branch_name: &str,
        reason: Option<BranchReason>,
        cov: &mut Coverage,
    ) {
        if branch_name == MAIN || self.store.get_ref(branch_name).is_ok() || role == SimRole::Read {
            return;
        }
        let scope = caller_for(role);
        match evaluate_branch_create(&self.policy, &scope, branch_name, reason) {
            Ok(recorded) => {
                assert_eq!(recorded, reason, "{ctx}: recorded reason mismatch");
                let from = self.store.get_ref(MAIN).unwrap();
                self.store.cas_ref(branch_name, None, from).unwrap();
                self.audit.insert(
                    branch_name.to_owned(),
                    AuditRecord {
                        creator_role: role,
                        reason: recorded,
                        policy_at_creation: self.policy.clone(),
                    },
                );
                if role == SimRole::Admin && !self.allow_agent_ever_enabled && recorded.is_none() {
                    cov.admin_default_none += 1;
                }
                if role == SimRole::Commit && recorded.is_some() {
                    cov.agent_allowed_create += 1;
                }
                if role == SimRole::Admin
                    && self.policy.require_reason_for_admin
                    && recorded.is_some()
                {
                    cov.admin_required_reason += 1;
                }
                if role == SimRole::Admin
                    && !self.policy.require_reason_for_admin
                    && self.policy.allowed_reasons.is_empty()
                    && recorded.is_some()
                {
                    cov.admin_empty_allowed_set += 1;
                }
            }
            Err(violation) => {
                assert_eq!(violation.rule_id, MAIN_FIRST_RULE_ID, "{ctx}");
                assert_eq!(violation.path, branch_name, "{ctx}");
                match violation.code.as_str() {
                    "main_first_branch_denied" => {
                        assert_eq!(role, SimRole::Commit, "{ctx}");
                        assert!(!self.policy.allow_agent_create, "{ctx}");
                        cov.denied_agent_default += 1;
                    }
                    "branch_reason_required" => {
                        assert!(reason.is_none(), "{ctx}");
                        cov.denied_missing_reason += 1;
                    }
                    "branch_reason_disallowed" => {
                        cov.denied_disallowed_reason += 1;
                    }
                    other => panic!("{ctx}: unexpected policy violation code {other}"),
                }
            }
        }
    }
}

fn root_snapshot() -> Snapshot {
    let mut ctrs = BTreeMap::new();
    ctrs.insert(
        "m0".to_owned(),
        Container::new("m0", "mock", "module", "m0.mock", false),
    );
    let mut syms = BTreeMap::new();
    syms.insert(
        "s0".to_owned(),
        make_symbol(
            "s0",
            "s0",
            "val",
            "m0",
            "1.0",
            &MockBody::default(),
            1,
            None,
        ),
    );
    Snapshot::from_maps(syms, ctrs)
}

fn caller_for(role: SimRole) -> CallerPolicyScope {
    CallerPolicyScope {
        agent_id: match role {
            SimRole::Read => "reader".to_owned(),
            SimRole::Commit => "agent".to_owned(),
            SimRole::Admin => "admin".to_owned(),
        },
        is_admin: role == SimRole::Admin,
        ..CallerPolicyScope::default()
    }
}

fn pick_role(rng: &mut SplitMix64) -> SimRole {
    match rng.gen_range(3) {
        0 => SimRole::Read,
        1 => SimRole::Commit,
        _ => SimRole::Admin,
    }
}

fn pick_reason(rng: &mut SplitMix64) -> Option<BranchReason> {
    match rng.gen_range(5) {
        0 => None,
        1 => Some(BranchReason::Experiment),
        2 => Some(BranchReason::BreakingMigration),
        3 => Some(BranchReason::Release),
        _ => Some(BranchReason::Quarantine),
    }
}

fn pick_allowed_reasons(rng: &mut SplitMix64) -> Vec<BranchReason> {
    match rng.gen_range(5) {
        0 => Vec::new(),
        1 => vec![BranchReason::Experiment],
        2 => vec![BranchReason::Experiment, BranchReason::Release],
        3 => vec![BranchReason::BreakingMigration, BranchReason::Quarantine],
        _ => BranchReason::all(),
    }
}

fn run_walks<S: ObjectStore>(
    label: &str,
    seeds: u64,
    steps: usize,
    mut open: impl FnMut(u64) -> S,
) -> Coverage {
    let mut cov = Coverage::default();
    for seed in 1..=seeds {
        let mut sim = SimState::new(open(seed), BranchPolicy::default());
        let engine = CommitEngine::new(1);
        let mut rng = SplitMix64::new(seed ^ 0xB4A4_C410_0367);

        for step in 0..steps {
            let ctx = format!("{label} seed={seed} step={step}");
            let role = pick_role(&mut rng);
            match rng.gen_range(10) {
                0..=5 => {
                    let name = BRANCH_POOL[rng.gen_range(5)];
                    let reason = pick_reason(&mut rng);
                    sim.try_create_branch(&ctx, role, name, reason, &mut cov);
                }
                6..=7 => {
                    let refs: Vec<String> = sim.store.list_refs().into_keys().collect();
                    let victim = refs[rng.gen_range(refs.len())].clone();
                    match engine.delete_ref(&mut sim.store, &victim) {
                        Ok(_) => {
                            assert_ne!(victim, MAIN, "{ctx}: main deleted");
                            assert!(sim.audit.remove(&victim).is_some(), "{ctx}: missing audit");
                            cov.deleted_non_main += 1;
                        }
                        Err(CommitError::ProtectedRef(name)) => {
                            assert_eq!(name, MAIN, "{ctx}");
                            cov.denied_main_delete += 1;
                        }
                        Err(other) => panic!("{ctx}: unexpected delete_ref error: {other}"),
                    }
                }
                _ => {
                    if role == SimRole::Admin {
                        sim.policy = BranchPolicy {
                            allow_agent_create: rng.gen_bool(),
                            require_reason_for_admin: rng.gen_bool(),
                            allowed_reasons: pick_allowed_reasons(&mut rng),
                        };
                        sim.allow_agent_ever_enabled |= sim.policy.allow_agent_create;
                    }
                }
            }
            sim.assert_invariants(&ctx);
        }
    }
    cov
}

#[test]
fn dst_branch_policy_invariants_memory_store() {
    let cov = run_walks("memory", 64, 120, |_| {
        MemoryStore::init_with_root(root_snapshot(), MAIN).0
    });
    assert_ne!(cov.admin_default_none, 0, "admin default create not hit");
    assert_ne!(cov.agent_allowed_create, 0, "agent allowed create not hit");
    assert_ne!(
        cov.admin_required_reason, 0,
        "admin required reason not hit"
    );
    assert_ne!(
        cov.admin_empty_allowed_set, 0,
        "admin empty allowed_reasons not hit"
    );
    assert_ne!(cov.deleted_non_main, 0, "non-main delete not hit");
    assert_ne!(cov.denied_main_delete, 0, "main delete protection not hit");
    assert_ne!(cov.denied_agent_default, 0, "agent default deny not hit");
    assert_ne!(cov.denied_missing_reason, 0, "missing reason deny not hit");
    assert_ne!(
        cov.denied_disallowed_reason, 0,
        "disallowed reason deny not hit"
    );
}

#[test]
fn dst_branch_policy_invariants_sqlite_store() {
    let cov = run_walks("sqlite", 24, 100, |_| {
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        store.ensure_root(root_snapshot(), MAIN).unwrap();
        store
    });
    assert_ne!(cov.admin_default_none, 0);
    assert_ne!(cov.agent_allowed_create, 0);
    assert_ne!(cov.deleted_non_main, 0);
}

#[test]
fn dst_default_policy_blocks_all_agent_branches_across_seeds() {
    let policy = RepoPolicy::default().branches;
    assert!(!policy.allow_agent_create);
    assert!(!policy.require_reason_for_admin);
    assert_eq!(policy.allowed_reasons, BranchReason::all());

    let (store, _) = MemoryStore::init_with_root(root_snapshot(), MAIN);
    let mut sim = SimState::new(store, policy);
    let mut cov = Coverage::default();
    let mut rng = SplitMix64::new(0x367_DEAD_BEEF);

    for step in 0..200 {
        let ctx = format!("default-only step={step}");
        let role = if step % 3 == 0 {
            SimRole::Admin
        } else {
            SimRole::Commit
        };
        let name = format!("b/{step}");
        let reason = pick_reason(&mut rng);
        sim.try_create_branch(&ctx, role, &name, reason, &mut cov);
        sim.assert_invariants(&ctx);
    }
    assert_ne!(cov.denied_agent_default, 0);
    assert_ne!(cov.admin_default_none, 0);
}

const ANCHOR_POOL: [&str; 7] = [
    MAIN,
    "origin-main",
    "upstream-main",
    "vendor-base",
    "develop",
    "exp/a",
    "synced",
];

/// A `[bridges.git]` setting and the ref it makes Git depend on beyond `main` and `origin-*`;
/// `None` for a setting that cannot be read.
const BRIDGES: [(&str, Option<&str>); 5] = [
    ("", Some(MAIN)),
    ("remote = \"upstream\"", Some("upstream-main")),
    ("tracking_ref = \"vendor-base\"", Some("vendor-base")),
    ("branch = \"develop\"", Some("develop")),
    ("remote = 7", None),
];

fn bridged_store(adapter: &RouterAdapter, setting: &str) -> MemoryStore {
    let config = format!("[bridges.git]\n{setting}\n");
    let parsed = adapter.parse_in_memory("sace.toml", &config).unwrap();
    MemoryStore::init_with_root(Snapshot::from_maps(parsed.symbols, parsed.containers), MAIN).0
}

/// `delete_branch` (`models/branch_delete.qnt`, `proofs/SACE/BranchDelete.lean`): over seeded ref
/// creations, Git syncs and deletes, a ref is deleted exactly when Git does not depend on it,
/// and nothing is deleted while the bridge setting cannot be read.
#[test]
fn dst_delete_keeps_every_ref_git_depends_on() {
    let adapter =
        RouterAdapter::new().with_fallback("text", Box::new(TextAdapter::from_spec("**").unwrap()));
    let (mut kept_tracking, mut kept_cursor, mut kept_unreadable, mut deleted) = (0, 0, 0, 0);
    for seed in 1u64..=60 {
        let mut rng = SplitMix64::new(seed ^ 0xB4_DE1E7E);
        let (setting, tracked) = BRIDGES[rng.gen_range(BRIDGES.len())];
        let mut store = bridged_store(&adapter, setting);
        let mut server = SgpServer::new(3, 64);
        server.set_caller_policy_scope(CallerPolicyScope::unrestricted_admin());
        let mut cursors = BTreeSet::new();
        for step in 0..80 {
            let ctx = format!("seed={seed} step={step} {setting}");
            let name = ANCHOR_POOL[rng.gen_range(ANCHOR_POOL.len())];
            let head = store.get_ref(MAIN).unwrap();
            let exists = store.get_ref(name).is_ok();
            match rng.gen_range(10) {
                0..=3 if !exists => store.cas_ref(name, None, head).unwrap(),
                4 if name != MAIN => {
                    let landing = GitSyncLanding::Ref {
                        ref_name: name,
                        expected: exists.then_some(head.as_str()),
                        commit_id: &head,
                    };
                    let sha = format!("{step:040x}");
                    store.commit_git_sync(landing, &sha).unwrap();
                    cursors.insert(name);
                }
                5..=9 if exists => {
                    let reply = server.handle(
                        &mut store,
                        &adapter,
                        &ToolRequest {
                            session_id: "admin".into(),
                            tool: "delete_branch".into(),
                            params: serde_json::json!({ "name": name }),
                        },
                    );
                    let git_named =
                        name == MAIN || name.starts_with("origin-") || tracked == Some(name);
                    let anchored = git_named || cursors.contains(name);
                    assert_eq!(
                        reply.ok,
                        !anchored && tracked.is_some(),
                        "{ctx} delete {name}: {}",
                        reply.result
                    );
                    assert_eq!(store.get_ref(name).is_ok(), !reply.ok, "{ctx}");
                    deleted += usize::from(reply.ok);
                    kept_tracking +=
                        usize::from(!reply.ok && tracked == Some(name) && name != MAIN);
                    kept_cursor += usize::from(!reply.ok && !git_named && cursors.contains(name));
                    kept_unreadable += usize::from(!reply.ok && !anchored);
                }
                _ => {}
            }
        }
    }
    assert!(
        kept_tracking > 0 && kept_cursor > 0 && kept_unreadable > 0 && deleted > 0,
        "{kept_tracking} {kept_cursor} {kept_unreadable} {deleted}"
    );
}
