//! `gc_sweep` runs the opt-in scratch / Cargo target sweep (#231) over a fake temp root. The
//! opt-in is per-server instance state, so it never leaks into other servers or tests.

use sace_adapter_text::TextAdapter;
use sace_engine::MemoryStore;
use sace_sgp::scratch_gc::{
    LEGACY_TARGET_ROOT, ScratchGcConfig, TARGET_ROOT, remove_dir_all_forced,
};
use sace_sgp::{SgpServer, ToolRequest, ToolResponse};
use serde_json::json;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// PID of a child that already exited and was reaped.
fn exited_child_pid() -> io::Result<u32> {
    let mut child = sace_host::command(std::env::current_exe()?)
        .arg("--list")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let pid = child.id();
    child.wait()?;
    Ok(pid)
}

fn gc_sweep(server: &mut SgpServer, store: &mut MemoryStore) -> ToolResponse {
    let request = ToolRequest {
        session_id: "ops".into(),
        tool: "gc_sweep".into(),
        params: json!({}),
    };
    server.handle(store, &TextAdapter::new(), &request)
}

fn target_with_payload(root: &Path, pid: u32) -> io::Result<PathBuf> {
    let dir = root
        .join(TARGET_ROOT)
        .join(format!("0123456789abcdef-p{pid}"));
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("payload.bin"), b"abcd")?;
    Ok(dir)
}

#[test]
fn gc_sweep_reaps_dead_owner_targets_only_once_opted_in() {
    let root = std::env::temp_dir().join(format!("sace-scratch-gc-it-{}", std::process::id()));
    remove_dir_all_forced(&root).unwrap();
    let dead = target_with_payload(&root, exited_child_pid().unwrap()).unwrap();
    let own = target_with_payload(&root, std::process::id()).unwrap();
    let mut server = SgpServer::new(2, 10);
    let mut store = MemoryStore::new();

    // Not opted in: the reply has no `scratch` section and nothing on disk is touched.
    let off = gc_sweep(&mut server, &mut store);
    assert!(off.ok, "{}", off.result);
    assert!(off.result.get("scratch").is_none(), "{}", off.result);
    assert!(dead.is_dir());

    let mut server = server.with_scratch_gc(Some(ScratchGcConfig::new(root.clone())));
    assert_eq!(
        server.scratch_gc().map(ScratchGcConfig::temp_dir),
        Some(root.as_path())
    );
    // Another server in the same process is unaffected.
    let mut other = SgpServer::new(2, 10);
    assert!(
        gc_sweep(&mut other, &mut store)
            .result
            .get("scratch")
            .is_none()
    );
    let on = gc_sweep(&mut server, &mut store);
    assert!(on.ok, "{}", on.result);
    let scratch = &on.result["scratch"];
    assert_eq!(
        scratch["removed"].as_array().map(Vec::len),
        Some(1),
        "{scratch}"
    );
    assert_eq!(scratch["removed"][0]["kind"], "target_dir");
    assert_eq!(scratch["removed"][0]["reason"], "dead_owner");
    assert_eq!(scratch["reclaimed_bytes"], 4);
    assert!(on.result.get("reclaimed_snapshots").is_some());
    assert!(!dead.exists(), "the dead owner's target dir is reaped");
    assert!(
        own.join("payload.bin").is_file(),
        "this live process's target dir is kept"
    );

    remove_dir_all_forced(&root).unwrap();
}

/// Issue #282: `run_tests` now builds into the compact `sace-t/<8 hex>-p<pid>` under a (possibly
/// short) scratch root, while older processes left `sace-test-target/<16 hex>-p<pid>` under the
/// temp dir: one `gc_sweep` reaps dead owners' dirs of both layouts across both roots.
#[test]
fn gc_sweep_reaps_compact_and_legacy_targets_across_the_scratch_and_temp_roots() {
    let base = std::env::temp_dir().join(format!("sace-scratch-gc-roots-{}", std::process::id()));
    remove_dir_all_forced(&base).unwrap();
    let temp = base.join("temp");
    let short = base.join("short");
    let dead_pid = exited_child_pid().unwrap();
    let make = |dir: PathBuf| -> PathBuf {
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("payload.bin"), b"abcd").unwrap();
        dir
    };
    let legacy = make(
        temp.join(LEGACY_TARGET_ROOT)
            .join(format!("0123456789abcdef-p{dead_pid}")),
    );
    let compact = make(
        short
            .join(TARGET_ROOT)
            .join(format!("01234567-p{dead_pid}")),
    );
    let own = make(
        short
            .join(TARGET_ROOT)
            .join(format!("01234567-p{}", std::process::id())),
    );
    let gc = ScratchGcConfig::new(temp.clone()).with_extra_root(short.clone());
    let mut server = SgpServer::new(2, 10).with_scratch_gc(Some(gc));
    let mut store = MemoryStore::new();

    let reply = gc_sweep(&mut server, &mut store);
    assert!(reply.ok, "{}", reply.result);
    let scratch = &reply.result["scratch"];
    assert_eq!(
        scratch["removed"].as_array().map(Vec::len),
        Some(2),
        "{scratch}"
    );
    assert!(
        !legacy.exists(),
        "the legacy target dir is reaped: {scratch}"
    );
    assert!(
        !compact.exists(),
        "the compact target dir is reaped: {scratch}"
    );
    assert!(
        own.join("payload.bin").is_file(),
        "the live owner's dir is kept"
    );

    remove_dir_all_forced(&base).unwrap();
}
