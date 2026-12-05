//! The ONE consolidated integration-test binary for the SACE workspace.
//!
//! Every integration suite is a module of this crate, so Cargo compiles and links a single test
//! executable instead of one per file (the dominant cost of `cargo test` on this workspace).
//! Add new suites as `mod <name>;` here, never as new files directly under `tests/`.
//!
//! The only other integration-test binary in the workspace is `sace-mcp/tests/mcp_stdio_e2e.rs`,
//! which must live in `sace-mcp` because it drives the real binary via `CARGO_BIN_EXE_sace-mcp`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

mod adapter_promotion_e2e;
mod authoring_and_tests_e2e;
mod bridges_e2e;
mod bulk_initial_import_dst;
mod dst_and_proptest;
mod durable_tx_restart_dst;
mod escape_fidelity_e2e;
mod extract_soundness_e2e;
mod gc_delete_ref_dst;
mod git_bridge_e2e;
mod github_sync_swarm_e2e;
mod go_adapter_e2e;
mod graph_audit_e2e;
mod group_commit_bisect_dst;
mod http_bridge_e2e;
mod incremental_sync_e2e;
mod merge_dag_hardening_dst;
mod merge_resolutions_e2e;
mod offlock_tx_e2e;

mod pinned_overlays_dst;
mod policy_adapter_rule_dst;
mod policy_gate_dst;
mod polyglot_and_fts_e2e;
mod pull_mirror_sync_e2e;
mod py_adapter_e2e;
mod quint_adapter_e2e;

mod quint_conformance;
mod remote_worker_pool_dst;
mod rs_adapter_e2e;
mod scale_and_discovery_e2e;
mod scope_parent_dst;
mod server_scheduler_lanes_dst;
mod sfc_adapter_e2e;
mod storage_and_tsgo_bench;
mod swarm_e2e;
mod swift_adapter_e2e;
mod test_gate_dst;
mod text_containers_e2e;
mod ts_adapter_e2e;
mod ws2_corpus;

use std::sync::atomic::{AtomicU64, Ordering};

/// Process-unique scratch suffix (`<pid>_<n>`): deterministic and collision-free across the
/// parallel tests of this single binary, with no clock read.
pub(crate) fn unique_suffix() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// The Python interpreter tests start when `SACE_PYTHON` is unset.
pub(crate) fn default_python() -> String {
    sace_host::resolve_python(None)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

/// A `Command` running the TypeScript adapter's `tsgo`. `node_modules/.bin/tsgo` is a POSIX sh
/// wrapper on Windows, so there the package's JS entry runs under `node` instead.
pub(crate) fn tsgo_command() -> std::process::Command {
    let ts =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/ts/node_modules");
    let bin = ts.join(".bin/tsgo");
    assert!(bin.exists(), "missing tsgo binary at {}", bin.display());
    if cfg!(windows) {
        let mut cmd = sace_host::command("node");
        cmd.arg(ts.join("@typescript/native-preview/bin/tsgo"));
        cmd
    } else {
        sace_host::command(bin)
    }
}

/// Create the symlink `link` -> `target` (relative targets resolve against `link`'s directory).
/// Delegates to [`sace_host::link_any`].
pub(crate) fn symlink(target: impl AsRef<std::path::Path>, link: impl AsRef<std::path::Path>) {
    sace_host::link_any(target.as_ref(), link.as_ref()).unwrap();
}

/// Benchmark-only timer: the ONE place the integration tests read a clock (latency numbers are
/// printed, never asserted on, so determinism of the suites is unaffected).
pub(crate) fn bench_timer() -> std::time::Instant {
    #[expect(
        clippy::disallowed_methods,
        reason = "benchmark wall-time measurement; never feeds engine state or assertions"
    )]
    std::time::Instant::now()
}

mod divergent_disk_validation_e2e;
mod git_export_safety_dst;
mod rebase_tx_rank_shift_dst;
