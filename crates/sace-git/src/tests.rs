mod first_parent_pull_tests {
    use crate::{PullOptions, PullOutcome, PullReport, SyncReport, merge_tracking_once};
    use sace_engine::slice::GitChanges;
    use sace_engine::{MemoryStore, ObjectStore, RouterAdapter};
    use sace_model::{Commit, CommitId, Snapshot};
    use std::collections::{BTreeMap, BTreeSet};

    fn child(store: &mut MemoryStore, parents: &[&CommitId], tag: &str) -> CommitId {
        let first = store.get_commit(parents[0]).unwrap();
        let seq = parents
            .iter()
            .map(|p| store.get_commit(p).unwrap().seq)
            .max()
            .unwrap()
            + 1;
        let parents = parents.iter().map(|p| (*p).clone()).collect();
        store
            .put_commit(Commit::new(
                parents,
                first.snapshot_id,
                tag,
                seq,
                BTreeSet::new(),
            ))
            .unwrap()
    }

    fn report(tracking: &CommitId) -> PullReport {
        PullReport {
            fetched: false,
            tracking_ref: "origin-main".into(),
            target_ref: "main".into(),
            sync: SyncReport {
                git_from: String::new(),
                git_to: String::new(),
                target_ref: "origin-main".into(),
                changes: GitChanges::default(),
                reimported_files: Vec::new(),
                reconciled_entire_tree: false,
                indexed_reconciliation: false,
                containers_written: BTreeSet::new(),
                containers_removed: BTreeSet::new(),
                symbols_written: BTreeSet::new(),
                provenance_restored: BTreeSet::new(),
                commit: None,
                head_commit_id: tracking.clone(),
                snapshot_id: String::new(),
            },
            tracking_commit_id: tracking.clone(),
            merged: false,
            outcome: PullOutcome::Conflicted,
            merge_commit: None,
            conflicts: Vec::new(),
            cas_retries: 0,
            worktree: None,
        }
    }

    /// Issue #257: a tracking commit that reaches the target HEAD only through its SECOND parent
    /// is merged (target HEAD stays `parents[0]`), never fast-forwarded; a first-parent
    /// descendant still fast-forwards.
    #[test]
    fn pull_fast_forwards_only_along_the_first_parent_chain() {
        let (mut store, root) = MemoryStore::init_with_root(
            Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()),
            "main",
        );
        let adapter = RouterAdapter::new();
        let head = child(&mut store, &[&root], "head");
        store.cas_ref("main", Some(&root), head.clone()).unwrap();
        let side = child(&mut store, &[&root], "side");
        let second_parent = child(&mut store, &[&side, &head], "upstream-merge");
        let opts = PullOptions::default();

        let mut r = report(&second_parent);
        merge_tracking_once(&mut store, &adapter, &opts, &second_parent, &mut r).unwrap();
        assert_eq!(r.outcome, PullOutcome::Merged, "{r:?}");
        let landed = store.get_ref("main").unwrap();
        assert_ne!(landed, second_parent, "never a second-parent fast-forward");
        assert_eq!(store.get_commit(&landed).unwrap().parents[0], head);

        let linear = child(&mut store, &[&landed], "linear");
        let mut r = report(&linear);
        merge_tracking_once(&mut store, &adapter, &opts, &linear, &mut r).unwrap();
        assert_eq!(r.outcome, PullOutcome::FastForward);
        assert_eq!(store.get_ref("main").unwrap(), linear);

        let mut r = report(&head);
        merge_tracking_once(&mut store, &adapter, &opts, &head, &mut r).unwrap();
        assert_eq!(r.outcome, PullOutcome::UpToDate);
    }
}
