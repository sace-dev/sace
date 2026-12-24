//! A unique prefix of a SACE commit id is accepted wherever a commit is, and an ambiguous one
//! lists its candidates.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helpers abort on setup failure by design"
)]

use sace_adapter_text::TextAdapter;
use sace_engine::{MemoryStore, ObjectStore};
use sace_model::{Commit, Snapshot};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn call(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    tool: &str,
    params: Value,
) -> (bool, Value) {
    let request = ToolRequest {
        session_id: "agent-prefix".into(),
        tool: tool.into(),
        params,
    };
    let reply = server.handle(store, &TextAdapter::new(), &request);
    (reply.ok, reply.result)
}

/// Land an empty commit by `agent` on top of `parent` as the new head of `branch`.
fn commit(store: &mut MemoryStore, branch: &str, parent: &str, agent: &str) -> String {
    let parent = store.get_commit(parent).unwrap();
    let head = store.get_ref(branch).ok();
    let id = store
        .put_commit(Commit::new(
            vec![parent.commit_id],
            parent.snapshot_id,
            agent,
            parent.seq + 1,
            BTreeSet::new(),
        ))
        .unwrap();
    store.cas_ref(branch, head.as_deref(), id.clone()).unwrap();
    id
}

fn root() -> (MemoryStore, String) {
    MemoryStore::init_with_root(
        Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()),
        "main",
    )
}

#[test]
fn a_unique_commit_prefix_resolves_for_reads_and_new_transactions() {
    let (mut store, root) = root();
    let mut server = SgpServer::new(1, 32);
    let base = commit(&mut store, "main", &root, "first");
    let head = commit(&mut store, "main", &base, "second");
    for params in [
        json!({ "from": &base[..12], "to": &head[..12] }),
        json!({ "from": &base[..12].to_uppercase(), "to": "main" }),
    ] {
        let (ok, diff) = call(&mut server, &mut store, "diff_refs", params);
        assert!(ok, "{diff}");
    }
    let (ok, begun) = call(
        &mut server,
        &mut store,
        "begin_tx",
        json!({ "base_commit": &base[..12] }),
    );
    assert!(ok, "{begun}");
    let tx = server
        .commit_engine()
        .active_tx(begun["tx_id"].as_u64().unwrap());
    assert_eq!(tx.map(|tx| &tx.base_commit), Some(&base));
}

#[test]
fn an_ambiguous_commit_prefix_lists_its_candidates() {
    let (mut store, root) = root();
    let mut server = SgpServer::new(1, 32);
    // Ids are content hashes: commit until two of them share their first four characters.
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let (first, second) = (0..100_000)
        .find_map(|index| {
            let name = format!("twin/{index}");
            let id = commit(&mut store, &name, &root, &name);
            seen.insert(id[..4].to_owned(), id.clone())
                .map(|other| (other, id))
        })
        .unwrap();
    let (ok, refused) = call(
        &mut server,
        &mut store,
        "diff_refs",
        json!({ "from": &first[..4], "to": "main" }),
    );
    assert!(!ok);
    let text = refused.to_string();
    assert!(text.contains("ambiguous"), "{text}");
    for id in [&first, &second] {
        assert!(text.contains(&id[..16]), "{id} in {text}");
    }
}
