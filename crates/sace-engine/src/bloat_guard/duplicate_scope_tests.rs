//! Directory-scoping regression tests for duplicate-helper detection.

use super::tests::{make_container, make_symbol, snapshot_from};
use super::*;

/// Bigram Jaccard with `JIT_ELEM_ADDR` is ~0.79: above the same-directory bar (2/3) but below
/// the cross-directory bar (4/5).
const LLVM_ELEM_ADDR: &str = "fn elem_addr(base: Ptr, idx: Val) -> Ptr { let offset = scale(idx, stride); let addr = add(base, offset); addr }";

const JIT_ELEM_ADDR: &str = "fn elem_addr(base: Ptr, idx: Val) -> Ptr { let offset = scale(idx, stride); let addr = add(base, offset); emit_gep(addr, zero) }";
const CRANELIFT_ELEM_ADDR: &str = "fn elem_addr(b: &mut Builder, base: Value, idx: Value) -> Value { let off = b.ins().imul_imm(idx, 8); b.ins().iadd(base, off) }";

/// Symbol ids flagged as duplicate helpers when a new private `elem_addr` (at `new_path`) is
/// added next to an existing private `elem_addr` (at `existing_path`).
fn flagged_elem_addr(
    existing_path: &str,
    existing_body: &str,
    new_path: &str,
    new_body: &str,
) -> Vec<String> {
    let existing = make_symbol(
        "sym_elem_addr_old",
        "ctr_old",
        "fn",
        "elem_addr",
        "private",
        existing_body,
        &[],
    );
    let new = make_symbol(
        "sym_elem_addr_new",
        "ctr_new",
        "fn",
        "elem_addr",
        "private",
        new_body,
        &[],
    );
    let before = snapshot_from(
        vec![make_container(
            "ctr_old",
            existing_path,
            &["sym_elem_addr_old"],
        )],
        vec![existing.clone()],
    );
    let after = snapshot_from(
        vec![
            make_container("ctr_old", existing_path, &["sym_elem_addr_old"]),
            make_container("ctr_new", new_path, &["sym_elem_addr_new"]),
        ],
        vec![existing, new],
    );
    let options = BloatPolicyOptions {
        enforcement: PolicyEnforcement::Error,
        duplicate_helpers: true,
        ..BloatPolicyOptions::default()
    };
    analyze_snapshots(&before, &after, None, &options)
        .signals
        .into_iter()
        .filter(|signal| signal.kind == BloatSignalKind::DuplicateHelper)
        .flat_map(|signal| signal.symbol_ids)
        .collect()
}

#[test]
fn copy_pasted_helper_in_another_directory_is_still_flagged() {
    let flagged = flagged_elem_addr(
        "src/llvm/foo.rs",
        LLVM_ELEM_ADDR,
        "src/jit/bar.rs",
        LLVM_ELEM_ADDR,
    );
    assert_eq!(flagged, vec!["sym_elem_addr_new".to_owned()]);
}

#[test]
fn same_directory_name_collision_with_similar_body_is_flagged() {
    let flagged = flagged_elem_addr(
        "src/llvm/foo.rs",
        LLVM_ELEM_ADDR,
        "src/llvm/bar.rs",
        JIT_ELEM_ADDR,
    );
    assert_eq!(flagged, vec!["sym_elem_addr_new".to_owned()]);
}

#[test]
fn same_named_helpers_in_sibling_backend_dirs_are_not_duplicates() {
    // Moderately similar bodies (flagged within one directory) are not flagged across siblings.
    let flagged = flagged_elem_addr(
        "src/llvm/foo.rs",
        LLVM_ELEM_ADDR,
        "src/jit/bar.rs",
        JIT_ELEM_ADDR,
    );
    assert!(flagged.is_empty(), "{flagged:?}");
    // Entirely different IR lowering with the same helper name is never a duplicate.
    let flagged = flagged_elem_addr(
        "src/llvm/foo.rs",
        LLVM_ELEM_ADDR,
        "src/jit/bar.rs",
        CRANELIFT_ELEM_ADDR,
    );
    assert!(flagged.is_empty(), "{flagged:?}");
}
