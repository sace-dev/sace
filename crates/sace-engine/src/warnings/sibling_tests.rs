//! Issue #184: passive, container-scoped, signature-only `sibling_additions`.

use super::*;
use crate::adapter::test_support::VocabAdapter;
use crate::store::MemoryStore;
use sace_model::{Commit, Container, Contract};

const READ: &str = "c_read";

/// The mock language's public visibilities: the engine itself knows none.
const TOY_PUBLIC: &[&str] = &["pub", "public", "export", "exported", "open"];

fn toy() -> VocabAdapter {
    VocabAdapter {
        public: TOY_PUBLIC,
        ..VocabAdapter::default()
    }
}

const OTHER: &str = "c_other";

fn sym(id: &str, container: &str, visibility: &str) -> SymbolVersion {
    SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "toy".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: container.into(),
        parent_id: None,
        visibility: visibility.into(),
        body: format!("fn {id}() {{ secret_body(); }}"),
        doc: String::new(),
        contract: Contract::new("toy", format!("fn {id}()")),
        refs: BTreeSet::new(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: format!("v_{id}"),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    }
}

/// A store whose refs advance by one full snapshot per `commit`.
#[derive(Debug, Default)]
struct Repo {
    store: MemoryStore,
    symbols: BTreeMap<SymbolId, SymbolVersion>,
    seq: u64,
}

impl Repo {
    /// `main` holding `symbols`.
    fn with(symbols: &[SymbolVersion]) -> Self {
        let mut repo = Self::default();
        repo.add("main", symbols);
        repo
    }

    /// Add `added` to the working set and commit it all to `ref_name`; returns the snapshot.
    fn add(&mut self, ref_name: &str, added: &[SymbolVersion]) -> String {
        for sv in added {
            self.symbols.insert(sv.symbol_id.clone(), sv.clone());
        }
        self.commit(ref_name)
    }

    fn commit(&mut self, ref_name: &str) -> String {
        self.seq += 1;
        let mut containers = BTreeMap::new();
        for (cid, path) in [(READ, "src/read.toy"), (OTHER, "src/other.toy")] {
            containers.insert(
                cid.to_string(),
                Container::new(cid, "toy", "file", path, false),
            );
        }
        for symbol in self.symbols.values() {
            containers
                .entry(symbol.container_id.clone())
                .or_insert_with(|| {
                    Container::new(
                        &symbol.container_id,
                        "toy",
                        "file",
                        &symbol.container_id,
                        false,
                    )
                });
        }
        let snapshot = Snapshot {
            snapshot_id: format!("snap_{}", self.seq),
            symbols: self.symbols.clone(),
            containers,
        };
        let snapshot_id = self.store.put_snapshot(snapshot).expect("snapshot");
        let parent = self.store.get_ref(ref_name).ok();
        let commit = Commit {
            commit_id: format!("commit_{}", self.seq),
            parents: parent.iter().cloned().collect(),
            snapshot_id: snapshot_id.clone(),
            agent_id: "teammate".into(),
            seq: self.seq,
            written_symbols: BTreeSet::new(),
            message: None,
            timestamp_ms: None,
        };
        let commit_id = self.store.put_commit(commit).expect("commit");
        self.store
            .cas_ref(ref_name, parent.as_deref(), commit_id)
            .expect("cas");
        snapshot_id
    }

    fn head(&self, ref_name: &str) -> String {
        ref_head_snapshot(&self.store, ref_name).expect("head")
    }

    /// `cursor` reads `ids` from `ref_name`'s HEAD, exactly as a read tool observes them.
    fn read(&self, cursor: &mut WarningCursor, ref_name: &str, ids: &[&str]) {
        let head = self.head(ref_name);
        let ids: BTreeSet<SymbolId> = ids.iter().map(|id| (*id).to_string()).collect();
        let read = self
            .store
            .get_symbols_in_snapshot(&head, &ids)
            .expect("read");
        cursor.track_read_containers(&self.store, ref_name, &head, &read);
        let delivery = cursor.on_tool_call_store(&self.store, &toy(), &head, &ids);
        assert!(delivery.sibling_additions.is_empty(), "{delivery:?}");
    }

    /// Any later tool call that returns no symbol.
    fn call(&self, cursor: &mut WarningCursor) -> WarningDelivery {
        cursor.on_tool_call_store(&self.store, &toy(), &self.head("main"), &BTreeSet::new())
    }
}

fn ids(delivery: &WarningDelivery) -> Vec<&str> {
    delivery
        .sibling_additions
        .iter()
        .map(|addition| addition.symbol_id.as_str())
        .collect()
}

#[test]
fn a_clean_call_carries_no_sibling_additions() {
    let repo = Repo::with(&[sym("a", READ, "pub"), sym("b", READ, "pub")]);
    let mut cursor = WarningCursor::new(5);
    repo.read(&mut cursor, "main", &["a"]);
    let delivery = repo.call(&mut cursor);
    assert!(delivery.sibling_additions.is_empty());
    assert_eq!(delivery.note, None);
    assert!(delivery.is_empty(), "{delivery:?}");
}

#[test]
fn a_teammate_public_addition_is_delivered_once_signature_only() {
    let mut repo = Repo::with(&[sym("a", READ, "pub")]);
    let mut cursor = WarningCursor::new(5);
    repo.read(&mut cursor, "main", &["a"]);
    repo.add("main", &[sym("fresh", READ, "exported")]);

    let first = repo.call(&mut cursor);
    let expected = SiblingAddition {
        symbol_id: "fresh".into(),
        container_id: READ.into(),
        path: "src/read.toy".into(),
        name: "fresh".into(),
        kind: "function".into(),
        signature: "fn fresh()".into(),
    };
    assert_eq!(first.sibling_additions, vec![expected]);
    assert_eq!(first.note.as_deref(), Some(SIBLING_ADDITIONS_NOTE));
    assert!(first.shown.is_empty(), "no stale noise: {first:?}");
    assert!(!first.is_empty());

    let second = repo.call(&mut cursor);
    assert!(second.is_empty() && second.note.is_none(), "{second:?}");
}

#[test]
fn additions_to_unread_containers_are_never_reported() {
    let mut repo = Repo::with(&[sym("a", READ, "pub"), sym("o", OTHER, "pub")]);
    let mut cursor = WarningCursor::new(5);
    repo.read(&mut cursor, "main", &["a"]);
    repo.add("main", &[sym("far", OTHER, "pub")]);
    assert!(repo.call(&mut cursor).is_empty());
}

#[test]
fn non_public_additions_are_never_reported() {
    let hidden = [
        "private",
        "internal",
        "crate",
        "pub(crate)",
        "pub(super)",
        "package",
        "protected",
        "local",
        "",
    ];
    let mut repo = Repo::with(&[sym("a", READ, "pub")]);
    let mut cursor = WarningCursor::new(5);
    repo.read(&mut cursor, "main", &["a"]);
    let added: Vec<SymbolVersion> = hidden
        .iter()
        .enumerate()
        .map(|(i, vis)| sym(&format!("hidden_{i}"), READ, vis))
        .collect();
    repo.add("main", &added);
    assert!(repo.call(&mut cursor).is_empty());
    for vis in hidden {
        assert!(!toy().is_public(&sym("h", READ, vis)), "{vis}");
    }
    for vis in ["pub", "Public", " export ", "exported", "open"] {
        assert!(toy().is_public(&sym("p", READ, vis)), "{vis}");
    }

    repo.add("main", &[sym("shown", READ, "public")]);
    assert_eq!(ids(&repo.call(&mut cursor)), vec!["shown"]);
}

/// The engine knows no visibility keyword: an adapter whose language does not call `pub`
/// public never reports it, while its own vocabulary is reported.
#[test]
fn publicity_is_the_adapters_call() {
    let other = VocabAdapter::default();
    let mut repo = Repo::with(&[sym("a", READ, "pub")]);
    let mut cursor = WarningCursor::new(5);
    let head = repo.head("main");
    let read_ids = BTreeSet::from(["a".to_string()]);
    let read = repo
        .store
        .get_symbols_in_snapshot(&head, &read_ids)
        .expect("read");
    cursor.track_read_containers(&repo.store, "main", &head, &read);
    cursor.on_tool_call_store(&repo.store, &other, &head, &read_ids);
    let head = repo.add(
        "main",
        &[sym("rusty", READ, "pub"), sym("own", READ, "visible")],
    );
    let delivery = cursor.on_tool_call_store(&repo.store, &other, &head, &BTreeSet::new());
    assert_eq!(ids(&delivery), vec!["own"]);
}

#[test]
fn deliveries_are_capped_and_leftovers_follow_once() {
    let mut repo = Repo::with(&[sym("a", READ, "pub")]);
    let mut cursor = WarningCursor::new(5);
    repo.read(&mut cursor, "main", &["a"]);
    let added: Vec<SymbolVersion> = (0..MAX_SIBLING_ADDITIONS + 2)
        .map(|i| sym(&format!("n{i}"), READ, "pub"))
        .collect();
    repo.add("main", &added);

    let first = repo.call(&mut cursor);
    assert_eq!(first.sibling_additions.len(), MAX_SIBLING_ADDITIONS);
    let second = repo.call(&mut cursor);
    assert_eq!(second.sibling_additions.len(), 2);
    assert!(repo.call(&mut cursor).is_empty());

    let mut all: Vec<&str> = ids(&first);
    all.extend(ids(&second));
    all.sort_unstable();
    all.dedup();
    assert_eq!(
        all.len(),
        MAX_SIBLING_ADDITIONS + 2,
        "each delivered exactly once"
    );
}

#[test]
fn the_session_s_own_writes_are_not_reported() {
    let mut repo = Repo::with(&[sym("a", READ, "pub")]);
    let mut cursor = WarningCursor::new(5);
    repo.read(&mut cursor, "main", &["a"]);
    let snapshot = repo.add("main", &[sym("mine", READ, "pub")]);
    cursor.note_own_writes(
        &repo.store,
        &snapshot,
        &BTreeSet::from(["mine".to_string()]),
    );
    assert!(repo.call(&mut cursor).is_empty());
}

#[test]
fn additions_are_diffed_within_the_ref_that_was_read() {
    let mut repo = Repo::with(&[sym("a", READ, "pub")]);
    repo.commit("feat");
    let mut cursor = WarningCursor::new(5);
    repo.read(&mut cursor, "feat", &["a"]);

    // Landing on `main` does not touch `feat`: nothing to report.
    repo.add("main", &[sym("later", READ, "pub")]);
    assert!(repo.call(&mut cursor).is_empty());

    // Once it lands on `feat`, it is new there.
    repo.commit("feat");
    assert_eq!(ids(&repo.call(&mut cursor)), vec!["later"]);
}

#[test]
fn merged_detached_reads_only_teach_the_ids_they_returned() {
    let mut repo = Repo::with(&[sym("a", READ, "pub")]);
    let mut cursor = WarningCursor::new(5);
    repo.read(&mut cursor, "main", &["a"]);
    repo.add("main", &[sym("fresh", READ, "pub")]);

    // A detached read of `a` on a scratch cursor sees `fresh` as a member, not as read.
    let mut scratch = WarningCursor::new(5);
    repo.read(&mut scratch, "main", &["a"]);
    cursor.merge_sibling_tracking(&scratch);
    assert_eq!(ids(&repo.call(&mut cursor)), vec!["fresh"]);

    // A container first read on the detached path is adopted.
    let mut fresh_cursor = WarningCursor::new(5);
    fresh_cursor.merge_sibling_tracking(&scratch);
    repo.add("main", &[sym("newer", READ, "pub")]);
    assert_eq!(ids(&repo.call(&mut fresh_cursor)), vec!["newer"]);
}

#[test]
fn discarded_deliveries_are_unreported_and_follow_later() {
    let mut repo = Repo::with(&[sym("a", READ, "pub")]);
    let old = repo.head("main");
    repo.add("main", &[sym("fresh", READ, "pub")]);

    // A detached scratch cursor reads `a` at an OLD snapshot (a tx base behind HEAD): its
    // own epilogue scans HEAD and reports `fresh` on a reply the host then discards.
    let mut scratch = WarningCursor::new(5);
    let ids_read = BTreeSet::from(["a".to_string()]);
    let read = repo
        .store
        .get_symbols_in_snapshot(&old, &ids_read)
        .expect("read");
    scratch.track_read_containers(&repo.store, "main", &old, &read);
    let discarded = scratch.on_tool_call_store(&repo.store, &toy(), &old, &ids_read);
    assert_eq!(ids(&discarded), vec!["fresh"]);
    scratch.unreport_sibling_additions(&discarded.sibling_additions);

    // The session cursor adopting that container still delivers `fresh`, exactly once.
    let mut cursor = WarningCursor::new(5);
    cursor.merge_sibling_tracking(&scratch);
    assert_eq!(ids(&repo.call(&mut cursor)), vec!["fresh"]);
    assert!(repo.call(&mut cursor).is_empty());
}

#[test]
fn tracked_containers_are_bounded() {
    let repo = Repo::with(&[]);
    let mut cursor = WarningCursor::new(5);
    let head = repo.head("main");
    let total = MAX_TRACKED_CONTAINERS + 10;
    for i in 0..total {
        let sv = sym(&format!("s{i}"), &format!("c{i}"), "pub");
        let read = BTreeMap::from([(sv.symbol_id.clone(), sv)]);
        cursor.track_read_containers(&repo.store, "main", &head, &read);
    }
    let tracked = &cursor.siblings.containers;
    assert_eq!(tracked.len(), MAX_TRACKED_CONTAINERS);
    let key = |i: usize| ("main".to_string(), format!("c{i}"));
    assert!(tracked.contains_key(&key(total - 1)), "most recent kept");
    assert!(!tracked.contains_key(&key(0)), "least recent evicted");

    // A commit id is not a ref: nothing to track.
    let mut other = WarningCursor::new(5);
    let sv = sym("x", READ, "pub");
    let read = BTreeMap::from([(sv.symbol_id.clone(), sv)]);
    other.track_read_containers(&repo.store, "commit_1", &head, &read);
    assert!(other.siblings.containers.is_empty());
}

#[test]
fn branch_additions_are_ref_scoped_public_capped_and_deduplicated() {
    let mut repo = Repo::with(&[sym("a", READ, "pub")]);
    repo.commit("feat");
    let mut cursor = WarningCursor::new(5);
    for branch in ["main", "feat"] {
        assert!(
            cursor
                .branch_additions_store(&repo.store, &toy(), branch, &repo.head(branch))
                .is_empty()
        );
    }

    let mut fresh: Vec<_> = (0..MAX_SIBLING_ADDITIONS + 2)
        .map(|i| sym(&format!("new_{i}"), "new", "pub"))
        .collect();
    fresh.push(sym("hidden", "new", "private"));
    fresh.push(sym("own", "new", "pub"));
    fresh.push(sym("existing_container", OTHER, "pub"));
    let snapshot = repo.add("main", &fresh);
    cursor.note_own_writes(&repo.store, &snapshot, &BTreeSet::from(["own".into()]));
    assert!(
        cursor
            .branch_additions_store(&repo.store, &toy(), "feat", &repo.head("feat"))
            .is_empty()
    );

    let first = cursor.branch_additions_store(&repo.store, &toy(), "main", &snapshot);
    assert_eq!(first.len(), MAX_SIBLING_ADDITIONS);
    let second = cursor.branch_additions_store(&repo.store, &toy(), "main", &snapshot);
    assert_eq!(second.len(), 2);
    let unique: BTreeSet<_> = first
        .iter()
        .chain(&second)
        .map(|addition| {
            assert!(addition.symbol_id.starts_with("new_"));
            assert_eq!(addition.signature, format!("fn {}()", addition.name));
            addition.symbol_id.as_str()
        })
        .collect();
    assert_eq!(unique.len(), MAX_SIBLING_ADDITIONS + 2);
    assert!(
        cursor
            .branch_additions_store(&repo.store, &toy(), "main", &snapshot)
            .is_empty()
    );
}

#[test]
fn on_tool_call_for_ref_delivers_branch_additions_and_counts_reuse_once() {
    let mut repo = Repo::with(&[sym("a", READ, "pub")]);
    let mut cursor = WarningCursor::new(5);
    let init_snap = repo.head("main");
    let first = cursor.on_tool_call_store_for_ref(
        &repo.store,
        &toy(),
        Some("main"),
        &init_snap,
        &BTreeSet::new(),
    );
    assert!(first.branch_additions.is_empty());
    assert_eq!(first.sibling_additions_reused, None);

    let snap = repo.add("main", &[sym("brand_new", "ctr_fresh", "pub")]);
    let delivered = cursor.on_tool_call_store_for_ref(
        &repo.store,
        &toy(),
        Some("main"),
        &snap,
        &BTreeSet::new(),
    );
    assert_eq!(delivered.branch_additions.len(), 1);
    assert_eq!(delivered.branch_additions[0].symbol_id, "brand_new");
    assert_eq!(delivered.sibling_additions_reused, None);

    let reused = cursor.on_tool_call_store_for_ref(
        &repo.store,
        &toy(),
        Some("main"),
        &snap,
        &BTreeSet::from(["brand_new".to_string()]),
    );
    assert_eq!(reused.sibling_additions_reused, Some(1));

    let second_read = cursor.on_tool_call_store_for_ref(
        &repo.store,
        &toy(),
        Some("main"),
        &snap,
        &BTreeSet::from(["brand_new".to_string()]),
    );
    assert_eq!(second_read.sibling_additions_reused, None);
}

#[test]
fn signatures_are_one_bounded_line() {
    let long = format!("pub fn \u{e9}{}(\n    x: u8,\n) -> R", "\u{fc}".repeat(200));
    let sig = one_line_signature(&long, "fallback");
    assert!(!sig.contains('\n'));
    assert_eq!(sig.chars().count(), MAX_SIBLING_SIGNATURE_CHARS);
    assert!(sig.ends_with('\u{2026}'));
    assert_eq!(one_line_signature("  fn  a( )\n", "x"), "fn a( )");
    assert_eq!(one_line_signature(" \n ", "name"), "name");
}
