use super::*;

#[cfg(unix)]
#[test]
fn non_unicode_environment_disables_exact_capture() {
    use std::os::unix::ffi::OsStringExt as _;

    let invalid = OsString::from_vec(vec![0xff]);
    assert!(captured_env([(OsString::from("INPUT"), invalid.clone())]).is_none());
    assert!(captured_env([(invalid.clone(), OsString::from("input"))]).is_none());
    assert_eq!(
        captured_env([(OsString::from("MFLAGS"), invalid)]),
        Some(BTreeMap::new())
    );
}

fn inv(name: &str, extra: &str, externs: &[&str]) -> Invocation {
    let mut args: Vec<String> = vec![
        "--crate-name".into(),
        name.into(),
        "--edition=2021".into(),
        "src/lib.rs".into(),
        "--error-format=json".into(),
        "--emit=dep-info,metadata".into(),
        "-C".into(),
        format!("extra-filename={extra}"),
        "--out-dir".into(),
        "/t/debug/deps".into(),
        "-C".into(),
        "incremental=/t/debug/incremental".into(),
        "-L".into(),
        "dependency=/t/debug/deps".into(),
    ];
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
fn parses_cargo_flags() {
    let u = inv(
        "checkout",
        "-abc",
        &["serde=/t/debug/deps/libserde-1.rmeta", "proc_macro"],
    );
    assert_eq!(u.crate_name(), Some("checkout"));
    assert_eq!(u.extra_filename(), "-abc");
    assert_eq!(u.out_dir(), Some("/t/debug/deps"));
    assert_eq!(u.crate_root(), Some("src/lib.rs"));
    assert_eq!(
        u.externs(),
        vec![("serde", "/t/debug/deps/libserde-1.rmeta")]
    );
    assert_eq!(u.lib_dirs(), vec!["/t/debug/deps"]);
    assert_eq!(
        u.outputs(),
        vec![
            "/t/debug/deps/libcheckout-abc.rmeta",
            "/t/debug/deps/libcheckout-abc.rlib"
        ]
    );
    assert!(u.is_primary_unit());
    let mut probe = u.clone();
    probe.args[1] = "___".into();
    assert!(!probe.is_primary_unit());
    let mut bs = u.clone();
    bs.args[1] = "build_script_build".into();
    assert!(!bs.is_primary_unit());
}

#[test]
fn direct_args_redirect_out_dir_and_local_externs_only() {
    let lib = inv("checkout", "-a", &[]);
    let bin = inv(
        "cli",
        "-b",
        &[
            "checkout=/t/debug/deps/libcheckout-a.rmeta",
            "serde=/t/debug/deps/libserde-1.rmeta",
        ],
    );
    let mut remap = BTreeMap::new();
    for o in lib.outputs() {
        let name = Path::new(&o)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        remap.insert(o, format!("/s/{name}"));
    }
    let args = bin.direct_args(Path::new("/s"), &remap);
    let joined = args.join(" ");
    assert!(joined.contains("--out-dir /s "), "{joined}");
    assert!(
        joined.contains("--extern checkout=/s/libcheckout-a.rmeta"),
        "{joined}"
    );
    assert!(
        joined.contains("--extern serde=/t/debug/deps/libserde-1.rmeta"),
        "{joined}"
    );
    assert!(
        joined.contains("-C incremental=/t/debug/incremental"),
        "{joined}"
    );
    assert_eq!(args[..2], ["-L", "dependency=/s"]);
    assert_eq!(
        args.len(),
        bin.args.len() + 2,
        "only the search path was added"
    );
    assert_eq!(
        bin.direct_args(Path::new("/s"), &BTreeMap::new()).len(),
        bin.args.len(),
        "no search path is needed without remapped artifacts"
    );
}

#[test]
fn topo_sort_puts_producers_first() {
    let lib = inv("checkout", "-a", &[]);
    let bin = inv("cli", "-b", &["checkout=/t/debug/deps/libcheckout-a.rmeta"]);
    let order = topo_sort(vec![bin.clone(), lib.clone()]).unwrap();
    assert_eq!(order, vec![lib.clone(), bin.clone()]);
    let cyc_a = inv("a", "-a", &["b=/t/debug/deps/libb-b.rmeta"]);
    let cyc_b = inv("b", "-b", &["a=/t/debug/deps/liba-a.rmeta"]);
    assert!(topo_sort(vec![cyc_a, cyc_b]).is_err());
}

#[test]
fn fingerprint_tracks_manifest_lock_and_dependency_artifacts() {
    let dir = std::env::temp_dir().join(format!("sace_rs_fp_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("deps")).unwrap();
    fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    let dep = dir.join("deps/libserde-1.rmeta");
    fs::write(&dep, "v1").unwrap();
    let dep_s = dep.to_string_lossy().to_string();
    let mut u = inv("x", "-a", &[]);
    u.args.push("--extern".into());
    u.args.push(format!("serde={dep_s}"));
    let arts: BTreeSet<String> = [dep_s.clone()].into_iter().collect();
    let units = vec![u];
    let fp0 = fingerprint(&dir, &units, &arts);
    assert_eq!(fp0, fingerprint(&dir, &units, &arts), "deterministic");

    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"x\"\n[features]\nf = []\n",
    )
    .unwrap();
    let fp1 = fingerprint(&dir, &units, &arts);
    assert_ne!(fp0, fp1, "manifest edit invalidates");

    fs::write(dir.join("Cargo.lock"), "# lock").unwrap();
    let fp2 = fingerprint(&dir, &units, &arts);
    assert_ne!(fp1, fp2, "lockfile edit invalidates");

    fs::write(&dep, "v2-longer").unwrap();
    let fp3 = fingerprint(&dir, &units, &arts);
    assert_ne!(fp2, fp3, "rebuilt dependency artifact invalidates");

    fs::remove_file(&dep).unwrap();
    assert_ne!(
        fp3,
        fingerprint(&dir, &units, &arts),
        "deleted .rmeta invalidates"
    );

    // Unrelated files appearing in the shared deps dir do NOT invalidate.
    fs::write(&dep, "v2-longer").unwrap();
    let fp4 = fingerprint(&dir, &units, &arts);
    fs::write(dir.join("deps/libother-9.rmeta"), "noise").unwrap();
    assert_eq!(fp4, fingerprint(&dir, &units, &arts));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dependency_artifacts_and_freshness_from_cargo_json() {
    let mirror = Path::new("/m");
    let out = [
        r#"{"reason":"compiler-artifact","manifest_path":"/reg/serde/Cargo.toml","target":{"kind":["lib"]},"filenames":["/t/libserde-1.rmeta"],"fresh":true}"#,
        r#"{"reason":"compiler-artifact","manifest_path":"/m/Cargo.toml","target":{"kind":["custom-build"]},"filenames":["/t/build/x/build_script_build"],"fresh":true}"#,
        r#"{"reason":"compiler-artifact","manifest_path":"/m/Cargo.toml","target":{"kind":["lib"]},"filenames":["/t/libx-a.rmeta"],"fresh":false}"#,
        r#"{"reason":"build-finished","success":true}"#,
    ]
    .join("\n");
    let arts = dependency_artifacts(&out, mirror);
    assert!(arts.contains("/t/libserde-1.rmeta"));
    assert!(arts.contains("/t/build/x/build_script_build"));
    assert!(
        !arts.contains("/t/libx-a.rmeta"),
        "primary outputs are excluded"
    );
    assert!(!capture_incomplete(&out, mirror));
    let fresh_primary = out.replace(r#""fresh":false"#, r#""fresh":true"#);
    assert!(capture_incomplete(&fresh_primary, mirror));
}

#[test]
fn replay_safety_rejects_unreported_externs_and_unbounded_build_scripts() {
    let lib = inv("checkout", "-a", &["serde=/t/debug/deps/libserde-1.rmeta"]);
    let bin = inv("cli", "-b", &["checkout=/t/debug/deps/libcheckout-a.rmeta"]);
    let arts: BTreeSet<String> = ["/t/debug/deps/libserde-1.rmeta".to_string()].into();
    assert!(replay_safe(&[lib.clone(), bin.clone()], &arts).is_ok());
    assert!(
        replay_safe(&[lib.clone(), bin], &BTreeSet::new()).is_err(),
        "serde unreported"
    );
    // A primary proc-macro's .dylib is not a replayed output: never cached.
    let user = inv("user", "-c", &["mac=/t/debug/deps/libmac-d.dylib"]);
    assert!(replay_safe(&[lib.clone(), user], &arts).is_err());

    let dir = std::env::temp_dir().join(format!("sace_rs_bs_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("build/x-1/out")).unwrap();
    let mut with_bs = lib.clone();
    with_bs.env.insert(
        "OUT_DIR".into(),
        dir.join("build/x-1/out").to_string_lossy().to_string(),
    );
    with_bs.env.insert(
        "CARGO_MANIFEST_DIR".into(),
        dir.to_string_lossy().to_string(),
    );
    fs::write(dir.join("build/x-1/output"), "cargo:rustc-cfg=foo\n").unwrap();
    assert!(
        build_script_inputs(&with_bs).is_err(),
        "re-runs on every edit"
    );
    assert!(replay_safe(&[with_bs.clone()], &arts).is_err());
    fs::write(
        dir.join("build/x-1/output"),
        "cargo:rustc-cfg=foo\ncargo::rerun-if-changed=proto\ncargo:rerun-if-env-changed=X\n",
    )
    .unwrap();
    let inputs = build_script_inputs(&with_bs).unwrap();
    assert!(inputs.contains(&dir.join("proto")), "{inputs:?}");
    assert!(replay_safe(&[with_bs.clone()], &arts).is_ok());
    // A file under a rerun-if-changed dir is part of the fingerprint.
    fs::create_dir_all(dir.join("proto")).unwrap();
    let fp0 = fingerprint(&dir, &[with_bs.clone()], &arts);
    fs::write(dir.join("proto/a.proto"), "syntax").unwrap();
    assert_ne!(fp0, fingerprint(&dir, &[with_bs], &arts));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn flag_cache_is_bounded_lru() {
    let mut c = FlagCache::default();
    for i in 0..MAX_FLAG_CACHE {
        c.insert(format!("k{i}"), Vec::new(), BTreeSet::new(), String::new());
    }
    assert!(
        c.get("k0").is_some(),
        "touch k0 so k1 becomes the LRU entry"
    );
    c.insert("new".into(), Vec::new(), BTreeSet::new(), String::new());
    assert_eq!(c.len(), MAX_FLAG_CACHE);
    assert!(c.contains("k0") && c.contains("new"));
    assert!(!c.contains("k1"), "least-recently-used entry evicted");
    c.remove("k0");
    assert!(c.get("k0").is_none());
}

#[test]
fn capture_files_round_trip() {
    let dir = std::env::temp_dir().join(format!("sace_rs_cap_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let lib = inv("checkout", "-a", &[]);
    let bin = inv("cli", "-b", &["checkout=/t/debug/deps/libcheckout-a.rmeta"]);
    record(&dir, &bin).unwrap();
    record(&dir, &lib).unwrap();
    assert_eq!(read_captures(&dir).unwrap(), vec![lib, bin]);
    let _ = fs::remove_dir_all(&dir);
    assert!(read_captures(&dir).unwrap().is_empty());
}

#[test]
fn windows_artifact_paths_match_captured_externs_on_every_host() {
    let producer = Invocation {
        rustc: String::new(),
        cwd: String::new(),
        args: [
            "--crate-name",
            "dep",
            "--out-dir",
            r"C:\target\deps",
            "src/lib.rs",
        ]
        .map(String::from)
        .into(),
        env: BTreeMap::new(),
    };
    let mut consumer = producer.clone();
    consumer.args[1] = "app".into();
    consumer
        .args
        .extend(["--extern".into(), r"dep=C:\target\deps\libdep.rmeta".into()]);
    let order = topo_sort(vec![consumer.clone(), producer.clone()]).unwrap();
    assert_eq!(order, [producer, consumer.clone()]);
    assert!(replay_safe(&order, &BTreeSet::new()).is_ok());
    let remap = BTreeMap::from([(
        "C:/target/deps/libdep.rmeta".into(),
        "direct/libdep.rmeta".into(),
    )]);
    assert!(
        consumer
            .direct_args(Path::new("direct"), &remap)
            .contains(&"dep=direct/libdep.rmeta".into())
    );
}
