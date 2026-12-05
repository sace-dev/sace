use super::*;

#[test]
fn profile_inherits_ci_does_not_fall_back_to_default_filter() {
    let tmp = std::env::temp_dir().join(format!("sace-nextest-inherits-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join(".config")).unwrap();
    fs::write(
        tmp.join(".config/nextest.toml"),
        r#"[profile.default]
default-filter = "not test(/_benchmark/)"

[profile.ci]
default-filter = "all()"

[profile.ci-fast]
inherits = "ci"
"#,
    )
    .unwrap();
    let run = vec![
        "cargo".to_owned(),
        "nextest".to_owned(),
        "run".to_owned(),
        "--profile".to_owned(),
        "ci-fast".to_owned(),
    ];
    // `ci-fast` inherits `ci`'s `all()`, which is not a negated filter, so `of_profile`
    // must return `None` instead of falling back to `default` and excluding `_benchmark`.
    assert!(DefaultFilter::of_profile(&tmp, &run).is_none());
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn inner_caret_anchor_in_regex_is_treated_as_opaque() {
    assert!(parse_negated_names("not test(/(^slow_|_bench$)/)").is_none());
}
