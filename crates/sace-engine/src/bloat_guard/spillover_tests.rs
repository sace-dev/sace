//! Micro-spillover exemptions: crate / module entrypoints and relocated (moved) files are never
//! spillovers, while a brand-new tiny file next to a near-cap sibling still is.

use super::tests::{make_container, make_symbol, snapshot_from};
use super::*;

fn spill_body(lines: usize) -> String {
    (0..lines)
        .map(|i| format!("let v{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn spillover_options() -> BloatPolicyOptions {
    BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        max_container_lines: Some(100),
        min_spillover_lines: Some(20),
        ..BloatPolicyOptions::default()
    }
}

/// `before`: a 90-line `src/gen/big.rs` (near the 100-line cap) holding `sym_big` and a
/// 4-line `src/old/kotlin_rt.rs` holding `sym_rt`.
fn near_cap_before() -> Snapshot {
    snapshot_from(
        vec![
            make_container("ctr_big", "src/gen/big.rs", &["sym_big"]),
            make_container("ctr_rt_old", "src/old/kotlin_rt.rs", &["sym_rt"]),
        ],
        vec![
            make_symbol(
                "sym_big",
                "ctr_big",
                "function",
                "big",
                "public",
                &spill_body(90),
                &[],
            ),
            make_symbol(
                "sym_rt",
                "ctr_rt_old",
                "function",
                "rt",
                "public",
                &spill_body(4),
                &[],
            ),
        ],
    )
}

fn spillover_paths(before: &Snapshot, after: &Snapshot) -> Vec<String> {
    analyze_snapshots(before, after, None, &spillover_options())
        .signals
        .into_iter()
        .filter(|signal| signal.kind == BloatSignalKind::MicroSpillover)
        .filter_map(|signal| signal.container_paths.into_iter().next())
        .collect()
}

#[test]
fn micro_spillover_exempts_crate_roots_and_entrypoint_files() {
    let before = near_cap_before();
    let mut after = before.clone();
    for (index, file) in [
        "lib.rs",
        "mod.rs",
        "main.rs",
        "index.ts",
        "index.tsx",
        "index.js",
        "__init__.py",
        "tiny.rs",
    ]
    .into_iter()
    .enumerate()
    {
        let cid = format!("ctr_new_{index}");
        let sid = format!("sym_new_{index}");
        after.containers.insert(
            cid.clone(),
            make_container(&cid, &format!("src/gen/{file}"), &[sid.as_str()]),
        );
        after.symbols.insert(
            sid.clone(),
            make_symbol(
                &sid,
                &cid,
                "function",
                &format!("new_{index}"),
                "public",
                &spill_body(3),
                &[],
            ),
        );
    }
    assert_eq!(
        spillover_paths(&before, &after),
        vec!["src/gen/tiny.rs".to_owned()]
    );
}

#[test]
fn micro_spillover_exempts_relocated_files() {
    let before = near_cap_before();
    let mut after = before.clone();
    after.containers.remove("ctr_rt_old");
    after.containers.insert(
        "ctr_rt_new".into(),
        make_container("ctr_rt_new", "src/gen/kotlin_rt.rs", &["sym_rt"]),
    );
    let mut moved = before.symbols["sym_rt"].clone();
    moved.container_id = "ctr_rt_new".into();
    after.symbols.insert("sym_rt".into(), moved);
    assert!(spillover_paths(&before, &after).is_empty());
}

#[test]
fn micro_spillover_still_flags_symbols_moved_out_of_a_surviving_sibling() {
    let mut before = near_cap_before();
    before
        .containers
        .get_mut("ctr_big")
        .expect("big")
        .members
        .push("sym_tail".into());
    before.symbols.insert(
        "sym_tail".into(),
        make_symbol(
            "sym_tail",
            "ctr_big",
            "function",
            "tail",
            "public",
            &spill_body(3),
            &[],
        ),
    );
    let mut after = before.clone();
    after.containers.get_mut("ctr_big").expect("big").members = vec!["sym_big".into()];
    after.containers.insert(
        "ctr_spill".into(),
        make_container("ctr_spill", "src/gen/spill.rs", &["sym_tail"]),
    );
    let mut moved = before.symbols["sym_tail"].clone();
    moved.container_id = "ctr_spill".into();
    after.symbols.insert("sym_tail".into(), moved);
    assert_eq!(
        spillover_paths(&before, &after),
        vec!["src/gen/spill.rs".to_owned()]
    );
}
