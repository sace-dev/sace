#![allow(clippy::expect_used, clippy::unwrap_used, reason = "unit test suite")]

use super::SpawnConfig;
use std::fs;
use std::time::Duration;

#[test]
fn starts_a_cmd_shim_on_the_sidecar_path() {
    let dir = std::env::temp_dir().join(format!("sace-stdio-shim-{}", std::process::id()));
    fs::create_dir(&dir).expect("create shim directory");
    fs::write(
        dir.join("sace-stdio-test.cmd"),
        "@echo off\r\necho ready\r\n",
    )
    .expect("write sidecar shim");
    let result = SpawnConfig {
        program: "sace-stdio-test".into(),
        args: Vec::new(),
        envs: vec![("PATH".into(), dir.to_string_lossy().into_owned())],
    }
    .spawn_child(0);
    let reply = result.map(|pipe| pipe.replies.recv_timeout(Duration::from_secs(2)));
    fs::remove_dir_all(dir).expect("remove shim directory");
    assert_eq!(
        reply
            .expect("spawn sidecar shim")
            .expect("read a reply before the deadline")
            .expect("read reply from stdout")
            .trim(),
        "ready"
    );
}
