use super::{Result, client::LocalDaemonClient, options::Options};
use sace_git::{IgnorePaths, IgnoreSyncReport};
use sace_host::explain_path;
use std::path::{Component, Path, PathBuf};

pub(super) async fn run(home: &Path, args: &[String]) -> Result<()> {
    let Some((action, args)) = args.split_first() else {
        return Err("use `sace ignore sync` or `sace ignore explain <path>`".into());
    };
    match action.as_str() {
        "sync" => sync(home, args).await,
        "explain" => explain(args),
        _ => Err("use `sace ignore sync` or `sace ignore explain <path>`".into()),
    }
}

async fn sync(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(args, &["apply", "prune", "json"], &["repo"], 0)?;
    let client = LocalDaemonClient::local(home)?;
    let repo = client.repo(options.value("repo")).await?;
    let request = serde_json::json!({
        "apply": options.flag("apply"),
        "prune": options.flag("prune"),
    });
    let response = client
        .post(&format!("/v1/repos/{repo}/ignore/sync"), &request)
        .await?;
    let report: IgnoreSyncReport = serde_json::from_value(response["report"].clone())?;
    if options.flag("json") {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    if let Some(commit_id) = report.commit_id {
        println!("Applied in SACE commit {commit_id}");
        print_paths("Dropped from graph", &report.drop);
        print_paths("Added/restored to graph", &report.restore);
    } else if options.flag("apply") {
        println!("No graph changes.");
    } else {
        println!("Preview on main at {}", report.head_commit);
        print_paths("Will drop from graph", &report.drop);
        print_paths("Will add/restore to graph", &report.restore);
    }
    if report.live_external_callers > 0 {
        eprintln!(
            "Warning: {} live callers outside the dropped paths reference {} of the {} dropped symbols.",
            report.live_external_callers,
            report.externally_referenced_symbols,
            report.dropped_symbols
        );
    }
    if report.live_external_importing_files > 0 {
        eprintln!(
            "Warning: {} files outside the dropped paths import them.",
            report.live_external_importing_files
        );
    }
    for path in report.external_caller_paths {
        eprintln!("  {path}");
    }
    if !report.prior_policy_known {
        eprintln!(
            "This graph has no recorded .saceignore baseline. Earlier exclusions cannot be restored automatically."
        );
    }
    if let Some(reclaimed) = report.reclaimed_snapshots {
        println!(
            "Prune reclaimed {reclaimed} snapshots. Old snapshot contents may no longer be available."
        );
    }
    Ok(())
}

fn print_paths(label: &str, paths: &IgnorePaths) {
    println!("{label}: {} files", paths.count);
    for (path, count) in &paths.top_directories {
        println!("  {count:>5}  {path}");
    }
    for path in &paths.sample_paths {
        println!("         {path}");
    }
}

fn explain(args: &[String]) -> Result<()> {
    let options = Options::parse(args, &["json"], &["root"], 1)?;
    let value = options.positional.first().ok_or("explain needs a path")?;
    let input = Path::new(value);
    let cwd = sace_host::canonical_plain(&std::env::current_dir()?)?;
    let root = match options.value("root") {
        Some(root) => sace_host::canonical_plain(Path::new(root))?,
        None => git_root(&cwd).unwrap_or_else(|| cwd.clone()),
    };
    let absolute = if input.is_absolute() {
        input.to_path_buf()
    } else if options.value("root").is_some() {
        root.join(input)
    } else {
        cwd.join(input)
    };
    let relative = absolute
        .strip_prefix(&root)
        .map_err(|_| "path is outside the workspace")?;
    let mut relative = relative
        .components()
        .map(|component| match component {
            Component::Normal(part) => part.to_str().ok_or("path is not UTF-8"),
            _ => Err("path must be a plain workspace-relative path"),
        })
        .collect::<std::result::Result<Vec<_>, _>>()?
        .join("/");
    if value.ends_with('/') || cfg!(windows) && value.ends_with('\\') {
        relative.push('/');
    }
    let explanation = explain_path(&root, &relative)?;
    let disposition = if explanation.included {
        "included"
    } else {
        "excluded"
    };
    if options.flag("json") {
        let rule = explanation.rule.map(|rule| {
            serde_json::json!({
                "source": rule.source, "line": rule.line, "pattern": rule.pattern,
            })
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "path": relative,
                "included": explanation.included,
                "tracked": explanation.tracked,
                "reason": explanation.reason,
                "rule": rule,
            }))?
        );
    } else if let Some(rule) = explanation.rule {
        println!(
            "{relative}: {disposition} ({}, {}:{}: {})",
            explanation.reason, rule.source, rule.line, rule.pattern
        );
    } else {
        println!("{relative}: {disposition} ({})", explanation.reason);
    }
    Ok(())
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    let result = sace_host::command("git")
        .current_dir(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    let path = std::str::from_utf8(&result.stdout)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    sace_host::canonical_plain(Path::new(path)).ok()
}
