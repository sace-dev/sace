//! "Did you mean" hints for unknown `sgp` commands, `sgp tx` actions and options.

use super::args::{UsageError, command_names, option_names, parse};
use super::plan::plan;
use super::suggest::{COMMAND_ALIASES, TX_ACTIONS, closest, edit_distance};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_string()).collect()
}

/// The usage error `sgp <args>` fails to parse with.
fn parse_error(args: &[&str]) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    match parse(&argv(args)) {
        Ok(parsed) => Err(format!("`{args:?}` parsed as {parsed:?}").into()),
        Err(error) => {
            assert!(error.is::<UsageError>(), "not a usage error: {error}");
            Ok(error.to_string())
        }
    }
}

#[test]
fn git_style_commands_point_at_the_real_sgp_command() -> TestResult {
    let status = parse_error(&["status"])?;
    assert!(
        status.starts_with("unknown command `status`. Did you mean `sgp diff`?"),
        "{status}"
    );
    assert!(status.contains("`sgp tx status`"), "{status}");
    assert!(status.ends_with("(see `sgp --help`)"), "{status}");

    let show = parse_error(&["show", "src/lib.rs"])?;
    assert!(show.contains("Did you mean `sgp read <target>`?"), "{show}");
    assert!(show.contains("`sgp diff <commit>`"), "{show}");

    let cat = parse_error(&["cat", "src/lib.rs"])?;
    assert!(cat.contains("Did you mean `sgp read <target>`?"), "{cat}");

    let log = parse_error(&["log", "--oneline"])?;
    assert!(
        log.starts_with("unknown command `log`: sgp has no commit log"),
        "{log}"
    );
    assert!(!log.contains("Did you mean"), "{log}");

    // Git commands that keep work never point at the destructive `sgp tx abort`.
    let stash = parse_error(&["stash"])?;
    assert!(!stash.contains("Did you mean"), "{stash}");
    assert!(stash.contains("persists on the server"), "{stash}");
    for word in ["reset", "restore"] {
        let message = parse_error(&[word])?;
        assert!(!message.contains("Did you mean"), "{message}");
        assert!(message.contains("WHOLE staged transaction"), "{message}");
    }

    let checkout = parse_error(&["checkout", "feat"])?;
    assert!(
        checkout.starts_with("unknown command `checkout`: the global `--ref <branch>`"),
        "{checkout}"
    );
    Ok(())
}

#[test]
fn every_alias_target_is_a_real_sgp_invocation() -> TestResult {
    let commands = command_names();
    for alias in COMMAND_ALIASES {
        assert!(
            !commands.contains(&alias.from),
            "alias `{}` shadows a real command",
            alias.from
        );
        let Some(target) = alias.suggest else {
            continue;
        };
        let words: Vec<&str> = target.split_whitespace().collect();
        assert_eq!(words.first(), Some(&"sgp"), "{target}");
        let parsed =
            parse(&argv(&words[1..])).map_err(|error| format!("alias `{target}`: {error}"))?;
        assert!(
            commands.contains(&parsed.command),
            "alias `{target}` names unknown command `{}`",
            parsed.command
        );
        if parsed.command == "tx" {
            let action = parsed.positional.first().map_or("status", String::as_str);
            assert!(TX_ACTIONS.contains(&action), "alias `{target}`");
        }
    }
    Ok(())
}

#[test]
fn typos_suggest_the_closest_command_and_tx_action() -> TestResult {
    for (typo, real) in [
        ("raed", "read"),
        ("grpe", "grep"),
        ("comit", "commit"),
        ("tset", "test"),
        ("serach", "search"),
        ("write", "write-file"),
        ("analyse", "analyze"),
    ] {
        let message = parse_error(&[typo])?;
        assert_eq!(
            message,
            format!("unknown command `{typo}`. Did you mean `sgp {real}`? (see `sgp --help`)")
        );
    }
    let no_input = |_: &str, _: Option<&str>, _: Option<&str>| Ok(String::new());
    let tx = plan(&parse(&argv(&["tx", "stauts"]))?, true, &no_input)
        .err()
        .ok_or("expected a usage error")?
        .to_string();
    assert!(
        tx.contains("not `stauts`. Did you mean `sgp tx status`?"),
        "{tx}"
    );
    let admin = super::tx_admin::parse_tx_admin_action(&parse(&argv(&["tx", "lsit"]))?)
        .err()
        .ok_or("expected a usage error")?
        .to_string();
    assert!(admin.contains("Did you mean `sgp tx list`?"), "{admin}");
    Ok(())
}

#[test]
fn far_or_short_words_get_no_suggestion() -> TestResult {
    for word in ["frobnicate", "zz", "q", "deploy"] {
        let message = parse_error(&[word])?;
        assert_eq!(
            message,
            format!("unknown command `{word}` (see `sgp --help`)"),
            "{word}"
        );
    }
    // Two-letter words never fuzzy-match `tx`, `pr` or `dep`.
    assert_eq!(closest("tz", &["tx", "pr"]), None);
    assert_eq!(closest("de", &["dep"]), None);
    // An ambiguous prefix suggests nothing.
    assert_eq!(closest("re", &["read", "rename", "replace"]), None);
    assert_eq!(
        closest("ren", &["read", "rename", "replace"]),
        Some("rename")
    );
    Ok(())
}

#[test]
fn unknown_flags_suggest_real_flags_or_explain_git_flags() -> TestResult {
    let stat = parse_error(&["diff", "--stat"])?;
    assert!(
        stat.starts_with("unknown option --stat for `sgp diff`: `sgp diff` has no --stat summary"),
        "{stat}"
    );
    for real in ["--seam-signals", "--prefix", "--validate"] {
        assert!(stat.contains(real), "missing {real}: {stat}");
        assert!(option_names(Some("diff")).contains(&&real[2..]));
    }
    let cached = parse_error(&["diff", "--cached"])?;
    assert!(
        cached.contains("already shows the staged transaction"),
        "{cached}"
    );

    let typo = parse_error(&["move", "a", "b", "--dryrun"])?;
    assert_eq!(
        typo,
        "unknown option --dryrun for `sgp move`. Did you mean `--dry-run`? (see `sgp --help`)"
    );
    let prefix = parse_error(&["test", "--impacted"])?;
    assert!(
        prefix.contains("Did you mean `--impacted-only`?"),
        "{prefix}"
    );
    let global = parse_error(&["read", "x", "--sesion", "k"])?;
    assert!(global.contains("Did you mean `--session`?"), "{global}");
    let branch = parse_error(&["diff", "--branch", "feat"])?;
    assert!(
        branch.contains("Did you mean `--ref <branch>`?"),
        "{branch}"
    );
    let commit_all = parse_error(&["commit", "-a", "-m", "x"])?;
    assert!(commit_all.contains("staged automatically"), "{commit_all}");

    let far = parse_error(&["grep", "x", "--frobnicate"])?;
    assert_eq!(
        far,
        "unknown option --frobnicate for `sgp grep` (see `sgp --help`)"
    );
    Ok(())
}

#[test]
fn sgp_help_word_is_the_help_flag() -> TestResult {
    assert_eq!(parse(&argv(&["help"]))?.command, "help");
    assert_eq!(parse(&argv(&["help", "commit"]))?.command, "help");
    Ok(())
}

#[test]
fn edit_distance_counts_transpositions_once() {
    assert_eq!(edit_distance("raed", "read"), 1);
    assert_eq!(edit_distance("", "abc"), 3);
    assert_eq!(edit_distance("kitten", "sitting"), 3);
    assert_eq!(edit_distance("same", "same"), 0);
}
