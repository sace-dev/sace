use sace_engine::{ObjectStore, StoreError};
use sace_model::{Container, SymbolVersion};
use sace_sgp::tx_diff::unified_diff;
use sace_store_sqlite::{SqliteStore, SymbolDiffKind};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct BranchDiffStats {
    pub symbols_added: usize,
    pub symbols_modified: usize,
    pub symbols_removed: usize,
    pub commits_ahead: usize,
    pub last_commit_ms: Option<u64>,
    pub last_agent_id: Option<String>,
    pub last_message: Option<String>,
}

pub(crate) struct BranchStatsCache {
    entries: Mutex<BTreeMap<(String, String), BranchDiffStats>>,
}

impl BranchStatsCache {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::default(),
        }
    }

    pub(crate) fn get_or_compute(
        &self,
        store: &SqliteStore,
        branch_commit: &str,
        base_commit: Option<&str>,
    ) -> BranchDiffStats {
        let key = (
            branch_commit.to_owned(),
            base_commit.unwrap_or_default().to_owned(),
        );
        if let Some(stats) = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return stats;
        }

        let stats = compute_branch_stats(store, branch_commit, base_commit);
        if stats.last_agent_id.is_some() {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            if entries.len() >= 512 && !entries.contains_key(&key) {
                entries.clear();
            }
            entries.insert(key, stats.clone());
        }
        stats
    }
}

pub(crate) fn compute_branch_stats(
    store: &SqliteStore,
    branch_commit: &str,
    base_commit: Option<&str>,
) -> BranchDiffStats {
    let Ok(tip) = store.get_commit(branch_commit) else {
        return BranchDiffStats::default();
    };
    let last_message = tip
        .message
        .as_deref()
        .and_then(|message| message.lines().next())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| line.chars().take(120).collect::<String>())
        .map(|line| line.trim_end().to_owned());
    let mut stats = BranchDiffStats {
        last_commit_ms: tip.timestamp_ms,
        last_agent_id: Some(tip.agent_id),
        last_message,
        ..BranchDiffStats::default()
    };

    let Some(base_commit) = base_commit.filter(|base| *base != branch_commit) else {
        return stats;
    };
    if let (Ok(branch), Ok(base)) = (store.ancestors(branch_commit), store.ancestors(base_commit)) {
        stats.commits_ahead = branch.difference(&base).count();
    }
    let Ok(base) = store.get_commit(base_commit) else {
        return stats;
    };
    if let Ok(changes) = store.diff_symbol_changes(&base.snapshot_id, &tip.snapshot_id) {
        for (_, kind) in changes {
            match kind {
                SymbolDiffKind::Added => stats.symbols_added += 1,
                SymbolDiffKind::Modified => stats.symbols_modified += 1,
                SymbolDiffKind::Removed => stats.symbols_removed += 1,
            }
        }
    }
    stats
}

pub(crate) fn compute_branch_diff(
    store: &SqliteStore,
    branch_name: &str,
    base_name: &str,
    base_commit: &str,
    branch_commit: &str,
    max_symbols: usize,
) -> Result<Value, StoreError> {
    let base_snapshot_id = store.get_commit(base_commit)?.snapshot_id;
    let branch_snapshot_id = store.get_commit(branch_commit)?.snapshot_id;
    let all_changes = store.diff_symbol_changes(&base_snapshot_id, &branch_snapshot_id)?;
    let total_changes = all_changes.len();
    let selected_ids: BTreeSet<String> = all_changes
        .iter()
        .take(max_symbols)
        .map(|(id, _)| id.clone())
        .collect();
    let before_syms = if selected_ids.is_empty() {
        BTreeMap::new()
    } else {
        store.get_symbols_in_snapshot(&base_snapshot_id, &selected_ids)?
    };
    let after_syms = if selected_ids.is_empty() {
        BTreeMap::new()
    } else {
        store.get_symbols_in_snapshot(&branch_snapshot_id, &selected_ids)?
    };
    let container_ids: BTreeSet<String> = before_syms
        .values()
        .chain(after_syms.values())
        .filter(|symbol| symbol.alive)
        .map(|symbol| symbol.container_id.clone())
        .collect();
    let before_ctrs = if container_ids.is_empty() {
        BTreeMap::new()
    } else {
        store.get_containers_in_snapshot(&base_snapshot_id, &container_ids)?
    };
    let after_ctrs = if container_ids.is_empty() {
        BTreeMap::new()
    } else {
        store.get_containers_in_snapshot(&branch_snapshot_id, &container_ids)?
    };
    let mut changes = Vec::with_capacity(selected_ids.len());
    for (id, _) in all_changes.iter().take(max_symbols) {
        let old = before_syms.get(id).filter(|symbol| symbol.alive);
        let new = after_syms.get(id).filter(|symbol| symbol.alive);
        if let Some(entry) = diff_entry(id, old, new, &before_ctrs, &after_ctrs) {
            changes.push(entry);
        }
    }
    Ok(json!({
        "branch": branch_name,
        "base": base_name,
        "commit_id": branch_commit,
        "base_commit_id": base_commit,
        "total_changes": total_changes,
        "truncated": total_changes > changes.len(),
        "changes": changes,
    }))
}

fn diff_entry(
    id: &str,
    old: Option<&SymbolVersion>,
    new: Option<&SymbolVersion>,
    before_ctrs: &BTreeMap<String, Container>,
    after_ctrs: &BTreeMap<String, Container>,
) -> Option<Value> {
    let symbol = new.or(old)?;
    let old_path = old
        .and_then(|symbol| before_ctrs.get(&symbol.container_id))
        .map(|container| container.path_meta.as_str());
    let new_path = new
        .and_then(|symbol| after_ctrs.get(&symbol.container_id))
        .map(|container| container.path_meta.as_str());
    let label = |side: &str, path: Option<&str>, symbol: Option<&SymbolVersion>| {
        symbol.map_or_else(
            || "/dev/null".to_owned(),
            |symbol| format!("{side}/{}::{}", path.unwrap_or("?"), symbol.display_name),
        )
    };
    let diff = unified_diff(
        old.map_or("", |symbol| symbol.body.as_str()),
        new.map_or("", |symbol| symbol.body.as_str()),
        &label("a", old_path, old),
        &label("b", new_path, new),
        3,
    );
    let status = match (old, new) {
        (None, _) => "created",
        (_, None) => "deleted",
        _ => "modified",
    };
    Some(json!({
        "symbol_id": id,
        "name": symbol.display_name,
        "kind": symbol.kind,
        "path": new_path.or(old_path),
        "status": status,
        "contract_changed": old.zip(new).is_some_and(|(old, new)| {
            old.contract.contract_hash != new.contract.contract_hash
        }),
        "diff": diff,
    }))
}

#[cfg(test)]
mod tests {
    use super::{BranchStatsCache, compute_branch_diff, compute_branch_stats};
    use sace_engine::{ObjectStore, StoreError};
    use sace_model::{Commit, Container, Contract, Snapshot, SymbolVersion};
    use sace_store_sqlite::SqliteStore;
    use std::collections::BTreeSet;

    fn symbol(id: &str, body: &str) -> SymbolVersion {
        let mut symbol = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: "fixture".into(),
            parent_id: None,
            visibility: "private".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("rust", format!("fn {id}();")),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        symbol.rehash();
        symbol
    }

    fn save(
        store: &mut SqliteStore,
        symbols: Vec<SymbolVersion>,
        parents: Vec<String>,
        seq: u64,
    ) -> Result<String, StoreError> {
        let mut container = Container::new("fixture", "rust", "module", "fixture.rs", false);
        container.members = symbols
            .iter()
            .filter(|symbol| symbol.alive)
            .map(|symbol| symbol.symbol_id.clone())
            .collect();
        container.rehash();
        let snapshot = Snapshot::from_maps(
            symbols
                .into_iter()
                .map(|symbol| (symbol.symbol_id.clone(), symbol))
                .collect(),
            [(container.container_id.clone(), container)].into(),
        );
        let snapshot_id = store.put_snapshot(snapshot)?;
        let message = format!("  {}  \nsecond line", "é".repeat(121));
        let commit = Commit::new(parents, snapshot_id, "agent", seq, BTreeSet::new())
            .with_meta(Some(message), Some(42));
        store.put_commit(commit)
    }

    fn fixture() -> Result<(SqliteStore, String, String), StoreError> {
        let mut store = SqliteStore::open_in_memory(8)?;
        let removed = symbol("removed", "old\n");
        let base = save(
            &mut store,
            vec![symbol("edited", "before\n"), removed.clone()],
            vec![],
            0,
        )?;
        let branch = save(
            &mut store,
            vec![
                symbol("added", "new\n"),
                symbol("edited", "after\n"),
                removed.deleted(),
            ],
            vec![base.clone()],
            1,
        )?;
        Ok((store, base, branch))
    }

    #[test]
    fn branch_stats_count_live_versions_and_tip_metadata() -> Result<(), StoreError> {
        let (store, base, branch) = fixture()?;
        let cache = BranchStatsCache::new();
        for _ in 0..2 {
            let stats = cache.get_or_compute(&store, &branch, Some(&base));
            assert_eq!(
                (
                    stats.symbols_added,
                    stats.symbols_modified,
                    stats.symbols_removed,
                ),
                (1, 1, 1)
            );
            assert_eq!(stats.commits_ahead, 1);
            assert_eq!(stats.last_agent_id.as_deref(), Some("agent"));
            assert_eq!(stats.last_commit_ms, Some(42));
            assert_eq!(stats.last_message, Some("é".repeat(120)));
        }
        for base in [None, Some(branch.as_str())] {
            let stats = compute_branch_stats(&store, &branch, base);
            assert_eq!(
                (
                    stats.symbols_added,
                    stats.symbols_modified,
                    stats.symbols_removed,
                    stats.commits_ahead,
                ),
                (0, 0, 0, 0)
            );
            assert_eq!(stats.last_commit_ms, Some(42));
        }
        Ok(())
    }

    #[test]
    fn branch_diff_contains_inspector_entries_and_reports_truncation() -> Result<(), StoreError> {
        let (store, base, branch) = fixture()?;
        let diff = compute_branch_diff(&store, "feature", "main", &base, &branch, 3)?;
        assert_eq!(diff["branch"], "feature");
        assert_eq!(diff["base"], "main");
        assert_eq!(diff["commit_id"], branch);
        assert_eq!(diff["base_commit_id"], base);
        assert_eq!(diff["total_changes"], 3);
        assert_eq!(diff["truncated"], false);
        assert_eq!(
            diff["changes"][0],
            serde_json::json!({
                "symbol_id": "added",
                "name": "added",
                "kind": "function",
                "path": "fixture.rs",
                "status": "created",
                "contract_changed": false,
                "diff": "--- /dev/null\n+++ b/fixture.rs::added\n@@ -0,0 +1,1 @@\n+new\n",
            })
        );
        assert_eq!(diff["changes"][1]["status"], "modified");
        assert_eq!(diff["changes"][2]["status"], "deleted");

        let limited = compute_branch_diff(&store, "feature", "main", &base, &branch, 1)?;
        assert_eq!(limited["total_changes"], 3);
        assert_eq!(limited["truncated"], true);
        assert_eq!(limited["changes"].as_array().map(Vec::len), Some(1));
        Ok(())
    }

    #[test]
    fn branch_stats_and_diff_work_via_ok_sql_without_loading_full_snapshots()
    -> Result<(), StoreError> {
        let (store, base, branch) = fixture()?;
        store.shrink_memory();
        let stats = compute_branch_stats(&store, &branch, Some(&base));
        assert_eq!(
            (
                stats.symbols_added,
                stats.symbols_modified,
                stats.symbols_removed
            ),
            (1, 1, 1)
        );
        let diff = compute_branch_diff(&store, "feature", "main", &base, &branch, 2)?;
        assert_eq!(diff["total_changes"], 3);
        assert_eq!(diff["truncated"], true);
        assert_eq!(diff["changes"].as_array().map(Vec::len), Some(2));
        Ok(())
    }
}
