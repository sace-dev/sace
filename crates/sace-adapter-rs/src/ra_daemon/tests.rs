use super::*;

#[test]
fn frames_round_trip_back_to_back_and_reject_garbage() {
    let a = json!({ "jsonrpc": "2.0", "id": 1, "result": { "x": "€ ✓" } });
    let b = json!({ "jsonrpc": "2.0", "method": "n" });
    let mut bytes = encode_frame(&a);
    bytes.extend(encode_frame(&b));
    let text = String::from_utf8(encode_frame(&a)).unwrap();
    assert!(text.starts_with(&format!("Content-Length: {}\r\n\r\n", a.to_string().len())));
    let mut r = std::io::Cursor::new(bytes);
    let got_a: Value = serde_json::from_slice(&read_frame(&mut r).unwrap().unwrap()).unwrap();
    let got_b: Value = serde_json::from_slice(&read_frame(&mut r).unwrap().unwrap()).unwrap();
    assert_eq!((got_a, got_b), (a, b));
    assert!(read_frame(&mut r).unwrap().is_none(), "clean EOF");

    let extra = b"content-length: 2\r\nContent-Type: application/vscode-jsonrpc\r\n\r\n{}";
    let mut r = std::io::Cursor::new(extra.to_vec());
    assert_eq!(read_frame(&mut r).unwrap().unwrap(), b"{}");
    for bad in [
        &b"Content-Length: 10\r\n\r\n{}"[..],
        b"Content-Length: 2\r\n",
        b"X: 1\r\n\r\n{}",
    ] {
        let mut r = std::io::Cursor::new(bad.to_vec());
        assert!(
            read_frame(&mut r).is_err(),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn uri_encoding() {
    assert_eq!(
        path_to_uri(Path::new("/tmp/a b/src/lib.rs")),
        "file:///tmp/a%20b/src/lib.rs"
    );
}

#[test]
fn windows_drive_verbatim_and_unc_paths_become_rfc8089_file_uris() {
    let uri = |p| sace_host::path_text_to_uri(p, true);
    assert_eq!(uri(r"C:\a b\src\lib.rs"), "file:///C:/a%20b/src/lib.rs");
    assert_eq!(uri(r"\\?\C:\ws\src\lib.rs"), "file:///C:/ws/src/lib.rs");
    assert_eq!(uri(r"\\server\share\lib.rs"), "file://server/share/lib.rs");
    assert_eq!(
        uri(r"\\?\UNC\server\share\lib.rs"),
        "file://server/share/lib.rs"
    );
    assert_eq!(uri("/tmp/x.rs"), "file:///tmp/x.rs");
    // Only the drive colon stays literal; a backslash is a separator on Windows alone.
    assert_eq!(uri(r"C:\a:b.rs"), "file:///C:/a%3Ab.rs");
    assert_eq!(
        sace_host::path_text_to_uri(r"/tmp/a\b.rs", false),
        "file:///tmp/a%5Cb.rs"
    );
}

#[test]
fn tasklist_csv_mem_usage_parses_across_locales_and_misses() {
    let row = |mem: &str| format!("\"rust-analyzer.exe\",\"4242\",\"Console\",\"1\",\"{mem}\"\r\n");
    assert_eq!(tasklist_mem_kib(&row("17,896 K")), Some(17_896));
    assert_eq!(tasklist_mem_kib(&row("1.234.567 K")), Some(1_234_567));
    assert_eq!(tasklist_mem_kib(&row("912 K")), Some(912));
    assert_eq!(
        tasklist_mem_kib("INFO: No tasks are running which match the specified criteria.\r\n"),
        None
    );
    assert_eq!(tasklist_mem_kib(""), None);
}

#[cfg(windows)]
#[test]
fn rss_of_this_process_is_sampled_on_windows() {
    assert!(rss_kib(std::process::id()).is_some_and(|kib| kib > 0));
}

#[test]
fn version_gate_discards_stale_and_unversioned() {
    let mut g = VersionGate::default();
    assert!(!g.accepts("src/a.rs", Some(1)), "never sent");
    assert_eq!(g.next("src/a.rs"), 1);
    assert_eq!(g.next("src/a.rs"), 2);
    assert!(g.accepts("src/a.rs", Some(2)));
    assert!(!g.accepts("src/a.rs", Some(1)), "stale");
    assert!(!g.accepts("src/a.rs", Some(3)), "future");
    assert!(!g.accepts("src/a.rs", None), "unversioned");
}

fn base_of<'a>(m: &'a BTreeMap<&'a str, &'a str>) -> impl FnMut(&str) -> Option<String> + 'a {
    |rel| m.get(rel).map(|s| (*s).to_string())
}

fn want(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

#[test]
fn vfs_opens_changes_noops_and_reverts_with_monotonic_versions() {
    let disk: BTreeMap<&str, &str> = [("src/a.rs", "A0"), ("src/b.rs", "B0")].into();
    let mut v = OverlayVfs::new(8);
    let acts = v
        .plan(&want(&[("src/a.rs", "A1")]), &mut base_of(&disk))
        .unwrap();
    assert_eq!(
        acts,
        vec![VfsAction::Open {
            rel: "src/a.rs".into(),
            version: 1,
            text: "A1".into()
        }]
    );
    assert!(
        v.plan(&want(&[("src/a.rs", "A1")]), &mut base_of(&disk))
            .unwrap()
            .is_empty()
    );
    let acts = v
        .plan(&want(&[("src/a.rs", "A2")]), &mut base_of(&disk))
        .unwrap();
    assert_eq!(
        acts,
        vec![VfsAction::Change {
            rel: "src/a.rs".into(),
            version: 2,
            text: "A2".into()
        }]
    );
    // Reverted to disk: a synchronous full-text change back to the base, never a didClose.
    let acts = v.plan(&want(&[]), &mut base_of(&disk)).unwrap();
    assert_eq!(
        acts,
        vec![VfsAction::Change {
            rel: "src/a.rs".into(),
            version: 3,
            text: "A0".into()
        }]
    );
    assert!(
        v.plan(&want(&[]), &mut base_of(&disk)).unwrap().is_empty(),
        "idempotent"
    );
    let acts = v
        .plan(&want(&[("src/a.rs", "A1")]), &mut base_of(&disk))
        .unwrap();
    assert_eq!(
        acts,
        vec![VfsAction::Change {
            rel: "src/a.rs".into(),
            version: 4,
            text: "A1".into()
        }]
    );
    assert_eq!(v.gate.current("src/a.rs"), Some(4));
}

#[test]
fn vfs_memory_only_file_leaving_forces_restart_without_mutating_state() {
    let disk: BTreeMap<&str, &str> = [("src/a.rs", "A0")].into();
    let mut v = OverlayVfs::new(8);
    v.plan(
        &want(&[("src/new.rs", "N1"), ("src/a.rs", "A1")]),
        &mut base_of(&disk),
    )
    .unwrap();
    let err = v
        .plan(&want(&[("src/a.rs", "A2")]), &mut base_of(&disk))
        .unwrap_err();
    assert!(matches!(err, PlanError::Restart(_)), "{err:?}");
    assert_eq!(
        v.gate.current("src/a.rs"),
        Some(1),
        "no version consumed on error"
    );
    assert_eq!(v.open_count(), 2);
}

#[test]
fn vfs_evicts_lru_base_equal_docs_and_refuses_over_cap() {
    let disk: BTreeMap<&str, &str> = [("a", "a0"), ("b", "b0"), ("c", "c0"), ("d", "d0")].into();
    let mut v = OverlayVfs::new(2);
    v.plan(&want(&[("a", "a1"), ("b", "b1")]), &mut base_of(&disk))
        .unwrap();
    v.plan(&want(&[("b", "b1")]), &mut base_of(&disk)).unwrap(); // `a` reverted, base-equal
    let acts = v
        .plan(&want(&[("b", "b1"), ("c", "c1")]), &mut base_of(&disk))
        .unwrap();
    assert_eq!(
        acts,
        vec![
            VfsAction::Open {
                rel: "c".into(),
                version: 1,
                text: "c1".into()
            },
            VfsAction::Close { rel: "a".into() },
        ]
    );
    assert_eq!(v.open_count(), 2);
    let err = v
        .plan(
            &want(&[("b", "b1"), ("c", "c1"), ("d", "d1")]),
            &mut base_of(&disk),
        )
        .unwrap_err();
    assert_eq!(err, PlanError::OverCap(3));
    assert_eq!(v.open_count(), 2, "state untouched on refusal");
    // A closed document that comes back is reopened with a fresh, higher version.
    let acts = v.plan(&want(&[("a", "a2")]), &mut base_of(&disk)).unwrap();
    assert!(acts.contains(&VfsAction::Open {
        rel: "a".into(),
        version: 3,
        text: "a2".into()
    }));
}
