use super::*;

fn cfg(pairs: &[(&str, &str)]) -> RaConfig {
    let map: BTreeMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    RaConfig::from_lookup(|var| map.get(var).cloned())
}

#[test]
fn budgets_default_when_unset_or_garbage() {
    let d = cfg(&[]);
    assert_eq!(d.init_timeout, Duration::from_secs(15));
    assert_eq!(d.timeout, Duration::from_secs(5));
    assert_eq!(d.max_requests, 500);
    assert_eq!(d.max_rss_kib, 1024 * 1024);
    assert_eq!(d.max_vfs_overlays, MAX_VFS_OVERLAYS);
    assert_eq!(
        MAX_VFS_OVERLAYS, 256,
        "large workspaces get a 256-document default"
    );
    let garbage = cfg(&[
        ("SACE_RS_RA_INIT_TIMEOUT_MS", "soon"),
        ("SACE_RS_RA_MAX_RSS_MIB", "-3"),
        ("SACE_RS_RA_MAX_VFS_OVERLAYS", "lots"),
    ]);
    assert_eq!(garbage, d, "unparsable values keep the defaults");
}

#[test]
fn budgets_are_read_from_their_variables() {
    let c = cfg(&[
        ("SACE_RS_RA_INIT_TIMEOUT_MS", " 60000 "),
        ("SACE_RS_RA_TIMEOUT_MS", "250"),
        ("SACE_RS_RA_MAX_REQUESTS", "7"),
        ("SACE_RS_RA_MAX_RSS_MIB", "4096"),
        ("SACE_RS_RA_MAX_VFS_OVERLAYS", "1024"),
    ]);
    assert_eq!(c.init_timeout, Duration::from_mins(1));
    assert_eq!(c.timeout, Duration::from_millis(250));
    assert_eq!(c.max_requests, 7);
    assert_eq!(c.max_rss_kib, 4096 * 1024);
    assert_eq!(c.max_vfs_overlays, 1024);
    assert_eq!(
        cfg(&[("SACE_RS_RA_MAX_VFS_OVERLAYS", "0")]).max_vfs_overlays,
        1,
        "a zero cap is clamped to one document"
    );
}

#[test]
fn overlay_cap_bounds_the_vfs_plan() {
    let c = cfg(&[("SACE_RS_RA_MAX_VFS_OVERLAYS", "2")]);
    let mut v = OverlayVfs::new(c.max_vfs_overlays);
    let want: BTreeMap<String, String> = (0..3)
        .map(|i| (format!("src/f{i}.rs"), format!("edited {i}")))
        .collect();
    let mut base = |_: &str| Some("disk".to_string());
    assert!(matches!(
        v.plan(&want, &mut base),
        Err(PlanError::OverCap(3))
    ));
    let two: BTreeMap<String, String> = want.into_iter().take(2).collect();
    assert!(v.plan(&two, &mut base).is_ok());
}
