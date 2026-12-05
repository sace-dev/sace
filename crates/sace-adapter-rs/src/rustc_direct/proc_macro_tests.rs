use super::*;

fn unit(name: &str, extra: &str, crate_type: &str, emit: &str, externs: &[&str]) -> Invocation {
    let mut args: Vec<String> = [
        "--crate-name",
        name,
        "--edition=2021",
        "src/lib.rs",
        "--crate-type",
        crate_type,
        emit,
        "-C",
        &format!("extra-filename={extra}"),
        "--out-dir",
        "/t/debug/deps",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    for e in externs {
        args.push("--extern".into());
        args.push((*e).into());
    }
    Invocation {
        rustc: "/tc/bin/rustc".into(),
        args,
        cwd: "/m".into(),
        env: BTreeMap::new(),
    }
}

#[test]
fn only_the_linking_proc_macro_unit_is_pinned() {
    let link = unit("mac", "-l", "proc-macro", "--emit=dep-info,link", &[]);
    let check = unit("mac", "-c", "proc-macro", "--emit=dep-info,metadata", &[]);
    let lib = unit("user", "-u", "lib", "--emit=dep-info,metadata", &[]);
    assert!(link.is_pinned_proc_macro());
    assert!(
        !check.is_pinned_proc_macro(),
        "the check unit is replayed like a lib"
    );
    assert!(!lib.is_pinned_proc_macro());
    let expected = if cfg!(windows) {
        "/t/debug/deps/mac-l.dll"
    } else if cfg!(target_os = "macos") {
        "/t/debug/deps/libmac-l.dylib"
    } else {
        "/t/debug/deps/libmac-l.so"
    };
    assert_eq!(link.pinned_outputs(), [expected]);
    assert!(check.pinned_outputs().is_empty());
    assert_eq!(
        link.dep_info(),
        Some(PathBuf::from("/t/debug/deps/mac-l.d"))
    );
}

#[test]
fn a_proc_macro_linking_a_workspace_unit_or_without_dep_info_is_never_cached() {
    let dep = unit("helper", "-h", "lib", "--emit=dep-info,metadata,link", &[]);
    let mac = unit(
        "mac",
        "-l",
        "proc-macro",
        "--emit=dep-info,link",
        &["helper=/t/debug/deps/libhelper-h.rlib"],
    );
    let err = replay_safe(&[dep, mac.clone()], &BTreeSet::new()).unwrap_err();
    assert!(err.contains("links the workspace unit"), "{err}");
    assert!(
        replay_safe(&[mac], &BTreeSet::new()).is_err(),
        "an unreported extern is never replayed either"
    );
    let lone = unit("mac", "-z", "proc-macro", "--emit=dep-info,link", &[]);
    let err = replay_safe(&[lone], &BTreeSet::new()).unwrap_err();
    assert!(err.contains("dep-info"), "{err}");
}

#[cfg(unix)]
fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

/// Run a real `cargo check --workspace` over `ws` with a shell `RUSTC_WRAPPER` that logs every
/// primary invocation, and rebuild the captured units from that log.
#[cfg(unix)]
fn capture(ws: &Path) -> (Vec<Invocation>, BTreeSet<String>, String) {
    use std::os::unix::fs::PermissionsExt as _;
    // One file per invocation: concurrent rustc processes never interleave their records.
    let log = ws.join("wrap-log");
    let _ = fs::remove_dir_all(&log);
    fs::create_dir_all(&log).unwrap();
    let wrapper = ws.join("wrap.sh");
    fs::write(
        &wrapper,
        "#!/bin/sh\nif [ -n \"$CARGO_PRIMARY_PACKAGE\" ]; then\n  f=$(mktemp \"$SACE_TEST_WRAPLOG/inv.XXXXXX\")\n  for a in \"$@\"; do printf '%s\\037' \"$a\"; done > \"$f\"\nfi\nexec \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let mut cmd = sace_host::command(crate::check::cargo_bin());
    for k in crate::check::CARGO_ENV_SCRUB {
        cmd.env_remove(k);
    }
    let out = cmd
        .args(["check", "--workspace", "--message-format=json", "--quiet"])
        .current_dir(ws)
        .env("CARGO_TARGET_DIR", ws.join("target"))
        .env("RUSTC_WRAPPER", &wrapper)
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .env("SACE_TEST_WRAPLOG", &log)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut units = Vec::new();
    let mut records: Vec<PathBuf> = fs::read_dir(&log)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    records.sort();
    for rec in records {
        let line = fs::read_to_string(rec).unwrap();
        let mut parts: Vec<String> = line
            .split('\u{1f}')
            .filter(|a| !a.is_empty())
            .map(String::from)
            .collect();
        let rustc = parts.remove(0);
        let inv = Invocation {
            rustc,
            args: parts,
            cwd: ws.to_string_lossy().to_string(),
            env: std::env::var("PATH")
                .map(|p| BTreeMap::from([("PATH".to_string(), p)]))
                .unwrap_or_default(),
        };
        if inv.is_primary_unit() && !units.contains(&inv) {
            units.push(inv);
        }
    }
    let arts = dependency_artifacts(&stdout, ws);
    (topo_sort(units).unwrap(), arts, stdout)
}

#[cfg(unix)]
#[test]
fn replay_loads_fresh_transitive_workspace_metadata() {
    let ws = std::env::temp_dir().join(format!("sace_rs_chain_{}", std::process::id()));
    let _ = fs::remove_dir_all(&ws);
    write(
        &ws,
        "Cargo.toml",
        "[workspace]\nmembers = [\"leaf\", \"middle\", \"app\"]\nresolver = \"2\"\n",
    );
    for (name, dependency, source) in [
        ("leaf", "", "pub struct Number(pub u32);\n"),
        (
            "middle",
            "[dependencies]\nleaf = { path = \"../leaf\" }\n",
            "pub fn number() -> leaf::Number { leaf::Number(1) }\n",
        ),
        (
            "app",
            "[dependencies]\nmiddle = { path = \"../middle\" }\n",
            "pub fn value() -> u32 { middle::number().0 }\n",
        ),
    ] {
        write(
            &ws,
            &format!("{name}/Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{dependency}"
            ),
        );
        write(&ws, &format!("{name}/src/lib.rs"), source);
    }

    let (units, artifacts, _) = capture(&ws);
    assert_eq!(units.len(), 3);
    replay_safe(&units, &artifacts).unwrap();
    write(
        &ws,
        "leaf/src/lib.rs",
        "pub struct Number(pub u32);\npub fn added() {}\n",
    );

    let out_dir = ws.join("direct-out");
    write(&out_dir, "libstale.rmeta", "artifact from a prior replay");
    let messages = run_direct(&units, &out_dir).unwrap();
    assert!(
        messages.iter().all(|message| message["level"] != "error"),
        "{messages:?}"
    );
    assert!(!out_dir.join("libstale.rmeta").exists());
    let _ = fs::remove_dir_all(&ws);
}

/// Real toolchain: a workspace whose primary proc-macro is untouched replays the crate that
/// uses it directly (its `.dylib` pinned), and editing the proc-macro moves the fingerprint.
#[cfg(unix)]
#[test]
fn untouched_proc_macro_allows_direct_replay_and_editing_it_forces_a_recapture() {
    let ws = std::env::temp_dir().join(format!("sace_rs_pm_{}", std::process::id()));
    let _ = fs::remove_dir_all(&ws);
    write(
        &ws,
        "Cargo.toml",
        "[workspace]\nmembers = [\"mac\", \"user\"]\nresolver = \"2\"\n",
    );
    write(
        &ws,
        "mac/Cargo.toml",
        "[package]\nname = \"mac\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
    );
    write(
        &ws,
        "mac/src/lib.rs",
        "mod helper;\nuse proc_macro::TokenStream;\n\n#[proc_macro]\npub fn answer(_i: TokenStream) -> TokenStream {\n    helper::value().parse().unwrap()\n}\n",
    );
    write(
        &ws,
        "mac/src/helper.rs",
        "pub fn value() -> &'static str {\n    \"42u32\"\n}\n",
    );
    write(
        &ws,
        "user/Cargo.toml",
        "[package]\nname = \"user\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmac = { path = \"../mac\" }\n",
    );
    write(
        &ws,
        "user/src/lib.rs",
        "pub fn f() -> u32 {\n    mac::answer!()\n}\n",
    );

    let (units, arts, stdout) = capture(&ws);
    assert!(!capture_incomplete(&stdout, &ws));
    assert!(
        units.iter().any(Invocation::is_pinned_proc_macro),
        "{units:#?}"
    );
    replay_safe(&units, &arts).expect("an untouched proc-macro no longer blocks replay");
    let fp0 = fingerprint(&ws, &units, &arts);
    let out_dir = ws.join("direct-out");

    // Edits to the crate that USES the macro: same fingerprint, real rustc verdicts.
    write(
        &ws,
        "user/src/lib.rs",
        "pub fn f() -> bool {\n    mac::answer!()\n}\n",
    );
    assert_eq!(fp0, fingerprint(&ws, &units, &arts));
    let msgs = run_direct(&units, &out_dir).unwrap();
    assert!(
        msgs.iter().any(|m| m["code"]["code"] == "E0308"),
        "type error through the pinned macro: {msgs:#?}"
    );
    write(
        &ws,
        "user/src/lib.rs",
        "pub fn f() -> u32 {\n    mac::answer!() + 1\n}\n",
    );
    let msgs = run_direct(&units, &out_dir).unwrap();
    assert!(
        !msgs
            .iter()
            .any(|m| m["level"].as_str().is_some_and(|l| l.starts_with("error"))),
        "{msgs:#?}"
    );

    // Editing the proc-macro crate (any file its dep-info lists) forces a re-capture.
    write(
        &ws,
        "mac/src/helper.rs",
        "pub fn value() -> &'static str {\n    \"true\"\n}\n",
    );
    assert_ne!(fp0, fingerprint(&ws, &units, &arts));
    let _ = fs::remove_dir_all(&ws);
}
