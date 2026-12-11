//! `plan_move_containers`: plain-text files move verbatim, and invalid moves fail closed.

use super::*;
use sace_engine::ContainerMoveRequest;

fn text_snapshot(adapter: &TextAdapter, files: &[(&str, &str)]) -> Snapshot {
    let mut snapshot = Snapshot::default();
    for (path, content) in files {
        let partial = adapter
            .parse_in_memory(path, content)
            .expect("parse_in_memory");
        snapshot.containers.extend(partial.containers);
        snapshot.symbols.extend(partial.symbols);
    }
    snapshot
}

fn text_move(from: &str, to: &str) -> ContainerMoveRequest {
    ContainerMoveRequest {
        from_path: from.into(),
        to_path: to.into(),
    }
}

fn runtime_fixture() -> (TextAdapter, Snapshot) {
    let adapter = TextAdapter::with_patterns([".c", ".txt"]).expect("patterns");
    let snapshot = text_snapshot(
        &adapter,
        &[
            ("emit/rt/c_dec_ops.c", "int dec(void) { return 1; }\n"),
            ("emit/rt/c_fmt.c", "int fmt;\n"),
            ("notes/a.txt", "a\n"),
        ],
    );
    (adapter, snapshot)
}

#[test]
fn text_moves_relocate_verbatim_and_expand_directories() {
    let (adapter, snapshot) = runtime_fixture();
    let plan = adapter
        .plan_move_containers(
            &snapshot,
            &[text_move(
                "./emit/rt/c_dec_ops.c",
                "crates/sal-emit/src/emit/rt/c_dec_ops.c",
            )],
        )
        .expect("plan");
    assert_eq!(plan.container_renames.len(), 1, "{plan:?}");
    let rename = &plan.container_renames[0];
    assert_eq!(rename.from_path, "emit/rt/c_dec_ops.c");
    assert_eq!(rename.to_path, "crates/sal-emit/src/emit/rt/c_dec_ops.c");
    assert!(rename.external_imports.is_none(), "{rename:?}");
    assert!(rename.symbol_rewrites.is_empty(), "{rename:?}");
    assert!(plan.file_rewrites.is_empty(), "{plan:?}");

    let dir = adapter
        .plan_move_containers(
            &snapshot,
            &[text_move("emit/rt/", "crates/sal-emit/src/emit/rt")],
        )
        .expect("directory plan");
    let pairs: Vec<(&str, &str)> = dir
        .container_renames
        .iter()
        .map(|r| (r.from_path.as_str(), r.to_path.as_str()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            (
                "emit/rt/c_dec_ops.c",
                "crates/sal-emit/src/emit/rt/c_dec_ops.c"
            ),
            ("emit/rt/c_fmt.c", "crates/sal-emit/src/emit/rt/c_fmt.c"),
        ]
    );
}

#[test]
fn text_moves_fail_closed() {
    let (adapter, mut snapshot) = runtime_fixture();
    let rust = Container::new("ctr_lib", "rust", "module", "src/lib.rs", false);
    snapshot.containers.insert("ctr_lib".into(), rust);
    let cases: Vec<(Vec<ContainerMoveRequest>, &str)> = vec![
        (Vec::new(), "empty"),
        (
            vec![text_move("emit/rt/c_dec_ops.c", "../escape.c")],
            "`..`",
        ),
        (
            vec![text_move("emit/rt/c_dec_ops.c", "/abs/c_dec_ops.c")],
            "absolute",
        ),
        (
            vec![text_move("emit/rt/missing.c", "out/missing.c")],
            "no container",
        ),
        (
            vec![text_move("emit/rt/c_dec_ops.c", "emit/rt/c_dec_ops.c")],
            "onto itself",
        ),
        (
            vec![text_move("emit/rt/c_dec_ops.c", "emit/rt/c_fmt.c")],
            "already exists",
        ),
        (
            vec![
                text_move("emit/rt/c_dec_ops.c", "out/x.c"),
                text_move("emit/rt/c_fmt.c", "out/x.c"),
            ],
            "duplicate move destination",
        ),
        (
            vec![
                text_move("emit/rt/c_dec_ops.c", "out/a.c"),
                text_move("emit/rt/c_dec_ops.c", "out/b.c"),
            ],
            "moved twice",
        ),
        (
            vec![text_move("emit/rt/c_dec_ops.c", "out/c_dec_ops.rs")],
            "not a selected text path",
        ),
        (
            vec![text_move("src/lib.rs", "out/lib.c")],
            "non-text container",
        ),
    ];
    for (moves, needle) in cases {
        let err = adapter
            .plan_move_containers(&snapshot, &moves)
            .expect_err(needle);
        assert!(err.contains(needle), "{needle}: {err}");
    }
}
