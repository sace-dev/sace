//! `run_tests` timeouts: a command killed at its deadline says so plainly on stderr (never
//! silently empty output), and a `[tests.<name>]` suite can opt into a longer limit with
//! `timeout_secs`.

#[test]
fn a_timed_out_run_says_so_and_names_the_per_suite_opt_in() {
    use super::exec::{Outcome, timeout_message};
    use super::{TestRunConfig, TestRunSpec};
    let message = timeout_message("cargo test -p x", 60_000, 300_000);
    assert!(message.contains("TIMED OUT after 60s"), "{message}");
    assert!(
        message.contains("`cargo test -p x` was killed"),
        "{message}"
    );
    assert!(
        message.contains("timeout_secs") && message.contains("ceiling 300s"),
        "{message}"
    );
    assert!(timeout_message("x", 1_500, 300_000).contains("TIMED OUT after 1500ms"));

    let spec = TestRunSpec::configured(
        TestRunConfig::default(),
        "sleep",
        vec!["9".into()],
        Some(2_000),
        None,
    );
    let outcome = |timed_out| Outcome {
        success: false,
        exit_code: None,
        timed_out,
        duration_ms: 2_000,
        stdout: String::new(),
        stderr: "partial".into(),
        truncated: false,
    };
    let noted = outcome(true).noting_timeout(&spec).stderr;
    assert!(
        noted.starts_with("partial\nsace: TIMED OUT after 2s: `sleep 9`"),
        "{noted}"
    );
    assert!(noted.ends_with('\n'), "{noted}");
    assert_eq!(outcome(false).noting_timeout(&spec).stderr, "partial");
}

#[test]
fn suite_timeout_secs_is_an_optional_positive_whole_number_of_seconds() {
    use crate::repo_config::{LocalConfig, RepoConfig};
    let config = RepoConfig::parse(
        "[tests.slow]\ncommand = [\"a\"]\ntimeout_secs = 120\n\n[tests.fast]\ncommand = [\"b\"]\n",
    )
    .expect("valid sace.toml");
    assert_eq!(config.tests["slow"].timeout_secs, Some(120));
    assert_eq!(config.tests["fast"].timeout_secs, None);
    let resolved = |name: &str, local: Option<&LocalConfig>| {
        config
            .resolve_suite(name, local)
            .expect("suite resolves")
            .timeout_secs
    };
    assert_eq!(resolved("slow", None), Some(120));
    assert_eq!(resolved("fast", None), None);
    let local = LocalConfig::parse("[tests.slow]\ntimeout_secs = 1_800\n").expect("local.toml");
    assert_eq!(resolved("slow", Some(&local)), Some(1_800));
    assert_eq!(resolved("fast", Some(&local)), None);

    let issues = |value: &str| -> Vec<String> {
        RepoConfig::parse(&format!(
            "[tests.x]\ncommand = [\"a\"]\ntimeout_secs = {value}\n"
        ))
        .expect_err("invalid timeout_secs")
        .iter()
        .map(ToString::to_string)
        .collect()
    };
    for (value, needle) in [
        ("0", "not 0"),
        ("\"60\"", "not a string"),
        ("true", "not a boolean"),
    ] {
        let found = issues(value);
        assert!(
            found
                .iter()
                .any(|issue| issue.starts_with("tests.x.timeout_secs: ")
                    && issue.contains("positive whole number of seconds")
                    && issue.contains(needle)),
            "{value}: {found:?}"
        );
    }
    for value in ["1.5", "-5", "1e3"] {
        let found = issues(value);
        assert!(found[0].contains("line 3"), "{value}: {found:?}");
    }
}
