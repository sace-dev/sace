//! `sace cache` subcommands for inspecting, pruning, clearing, and moving
//! the per-repository test result cache (`<repo>.test-cache.db`).

use super::Result;
use super::options::Options;
use crate::registry::RepoRegistry;
use sace_engine::{
    Clock, TestCachePruneOptions, TestCacheStore, parse_byte_size, parse_duration_ms,
};
use sace_store_sqlite::{SqliteStore, sidecar_path_for, test_cache_config_from_env};
use std::path::{Path, PathBuf};

const CACHE_USAGE: &str = "\
sace cache <subcommand> [options]

  stats  [--repo <id>] [--data-dir <dir>] [--db <path>] [--json]
         Show test cache size, entry count, budget, TTL, and sidecar path
  clear  [--repo <id>] [--data-dir <dir>] [--db <path>] [--json]
         Remove every cached test result for the repository
  prune  [--repo <id>] [--data-dir <dir>] [--db <path>] [--max-bytes <size>]
         [--max-age <duration>] [--json]
         Evict expired entries and enforce byte/entry budgets immediately
  export <path> [--repo <id>] [--data-dir <dir>] [--db <path>] [--json]
         Export passing test cache entries into a portable zstd bundle (for CI)
  import <path> [--repo <id>] [--data-dir <dir>] [--db <path>] [--json]
         Import passing test cache entries from a portable zstd bundle";

// @sace-calls run_blocking
pub(super) async fn run(home: &Path, args: &[String]) -> Result<()> {
    let Some((sub, rest)) = args.split_first() else {
        println!("{CACHE_USAGE}");
        return Ok(());
    };
    if matches!(sub.as_str(), "-h" | "--help" | "help") {
        println!("{CACHE_USAGE}");
        return Ok(());
    }
    let home = home.to_path_buf();
    let sub = sub.clone();
    let rest = rest.to_vec();
    tokio::task::spawn_blocking(move || run_blocking(&home, &sub, &rest)).await?
}

// @sace-calls cmd_stats
// @sace-calls cmd_clear
// @sace-calls cmd_prune
// @sace-calls cmd_export
// @sace-calls cmd_import
fn run_blocking(home: &Path, sub: &str, rest: &[String]) -> Result<()> {
    match sub {
        "stats" => cmd_stats(home, rest),
        "clear" => cmd_clear(home, rest),
        "prune" => cmd_prune(home, rest),
        "export" => cmd_export(home, rest),
        "import" => cmd_import(home, rest),
        _ => Err(format!("unknown cache subcommand `{sub}`. See `sace cache --help`.").into()),
    }
}

// @sace-calls open_store
// @sace-calls format_bytes
fn cmd_stats(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(args, &["json"], &["repo", "data-dir", "db"], 0)?;
    let (repo, db_path, store) = open_store(home, &options, true)?;
    let stats = store.test_cache_stats()?;
    let cache_path = store
        .test_cache_path()
        .unwrap_or_else(|| sidecar_path_for(&db_path));
    if options.flag("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "repo": repo,
                "cache_path": cache_path,
                "entries": stats.entries,
                "stored_bytes": stats.stored_bytes,
                "raw_bytes": stats.raw_bytes,
                "max_bytes": stats.max_bytes,
                "max_entries": stats.max_entries,
                "ttl_ms": stats.ttl_ms,
                "oldest_used_at": stats.oldest_used_at,
                "newest_used_at": stats.newest_used_at,
                "db_file_bytes": stats.db_file_bytes,
            }))?
        );
    } else {
        println!("repo:       {repo}");
        println!("path:       {}", cache_path.display());
        println!("entries:    {} / {}", stats.entries, stats.max_entries);
        println!(
            "stored:     {} / {} (raw {}, file {})",
            format_bytes(stats.stored_bytes),
            format_bytes(stats.max_bytes),
            format_bytes(stats.raw_bytes),
            format_bytes(stats.db_file_bytes),
        );
        println!("ttl_ms:     {}", stats.ttl_ms);
    }
    Ok(())
}

// @sace-calls open_store
fn cmd_clear(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(args, &["json"], &["repo", "data-dir", "db"], 0)?;
    let (repo, _db_path, mut store) = open_store(home, &options, false)?;
    let removed = store.clear_test_cache()?;
    if options.flag("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "repo": repo,
                "cleared_entries": removed,
            }))?
        );
    } else {
        println!("cleared {removed} cached test result(s) for {repo}");
    }
    Ok(())
}

// @sace-calls open_store
// @sace-calls format_bytes
fn cmd_prune(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(
        args,
        &["json"],
        &["repo", "data-dir", "db", "max-bytes", "max-age"],
        0,
    )?;
    let (repo, _db_path, mut store) = open_store(home, &options, false)?;
    let max_bytes = match options.value("max-bytes") {
        Some(raw) => Some(parse_byte_size(raw).map_err(|err| format!("--max-bytes: {err}"))?),
        None => None,
    };
    let max_age_ms = match options.value("max-age") {
        Some(raw) => Some(parse_duration_ms(raw).map_err(|err| format!("--max-age: {err}"))?),
        None => None,
    };
    let now_ms = sace_sgp::SystemClock.now_ms();
    let report = store.prune_test_cache(
        now_ms,
        TestCachePruneOptions {
            max_age_ms,
            max_bytes,
        },
    )?;
    if options.flag("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "repo": repo,
                "evicted_expired": report.evicted_expired,
                "evicted_lru": report.evicted_lru,
                "freed_bytes": report.freed_bytes,
                "remaining_entries": report.remaining_entries,
                "remaining_bytes": report.remaining_bytes,
            }))?
        );
    } else {
        println!(
            "pruned {repo}: expired={}, lru={}, freed={}, remaining={} entries ({})",
            report.evicted_expired,
            report.evicted_lru,
            format_bytes(report.freed_bytes),
            report.remaining_entries,
            format_bytes(report.remaining_bytes),
        );
    }
    Ok(())
}

// @sace-calls open_store
// @sace-calls format_bytes
fn cmd_export(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(args, &["json"], &["repo", "data-dir", "db", "out"], 1)?;
    let out = options
        .value("out")
        .or_else(|| options.positional.first().copied())
        .ok_or("sace cache export needs an output path")?;
    let (repo, _db_path, store) = open_store(home, &options, true)?;
    let out_path = Path::new(out);
    let (entries, bundle_bytes) = store.export_test_cache_file(out_path)?;
    if options.flag("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "repo": repo,
                "path": out_path,
                "exported_entries": entries,
                "bundle_bytes": bundle_bytes,
            }))?
        );
    } else {
        println!(
            "exported {entries} cached test result(s) for {repo} to {} ({})",
            out_path.display(),
            format_bytes(bundle_bytes),
        );
    }
    Ok(())
}

// @sace-calls open_store
fn cmd_import(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(args, &["json"], &["repo", "data-dir", "db", "in"], 1)?;
    let input = options
        .value("in")
        .or_else(|| options.positional.first().copied())
        .ok_or("sace cache import needs an input path")?;
    let (repo, _db_path, mut store) = open_store(home, &options, false)?;
    let in_path = Path::new(input);
    let imported = store.import_test_cache_file(in_path)?;
    if options.flag("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "repo": repo,
                "path": in_path,
                "imported_entries": imported,
            }))?
        );
    } else {
        println!(
            "imported {imported} cached test result(s) for {repo} from {}",
            in_path.display(),
        );
    }
    Ok(())
}

// @sace-calls resolve_db_path
fn open_store(
    home: &Path,
    options: &Options<'_>,
    require_existing_db: bool,
) -> Result<(String, PathBuf, SqliteStore)> {
    let (repo, db_path) = resolve_db_path(
        home,
        options.value("data-dir"),
        options.value("db"),
        options.value("repo"),
    )?;
    if require_existing_db && options.value("db").is_some() && !db_path.exists() {
        return Err(format!("database file `{}` does not exist", db_path.display()).into());
    }
    let store = SqliteStore::open(&db_path, 4)?;
    let free = sace_host::available_disk_bytes(&db_path);
    store.set_test_cache_config(test_cache_config_from_env(free));
    Ok((repo, db_path, store))
}

fn resolve_db_path(
    home: &Path,
    data_dir: Option<&str>,
    db_override: Option<&str>,
    repo_opt: Option<&str>,
) -> Result<(String, PathBuf)> {
    if let Some(db) = db_override {
        let path = PathBuf::from(db);
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("db")
            .trim_end_matches(".sace")
            .to_string();
        return Ok((name, path));
    }
    let data = data_dir.map_or_else(|| home.join("data"), PathBuf::from);
    let registry = RepoRegistry::open_at(data)?;
    if let Some(repo) = repo_opt {
        let entry = registry
            .get_entry(repo)
            .ok_or_else(|| format!("registered repo `{repo}` not found"))?;
        return Ok((entry.repo_id, entry.db_path));
    }
    let entries = registry.list();
    if let Ok(cwd) = std::env::current_dir()
        && let Some(matched) = entries
            .iter()
            .filter_map(|entry| {
                let root = entry.repo_root.as_deref()?;
                cwd.starts_with(root)
                    .then_some((root.as_os_str().len(), entry))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, entry)| entry)
    {
        return Ok((matched.repo_id.clone(), matched.db_path.clone()));
    }
    if entries.len() == 1 {
        let entry = &entries[0];
        return Ok((entry.repo_id.clone(), entry.db_path.clone()));
    }
    Err("multiple or zero repositories registered; pass --repo <id> or --db <path>".into())
}

#[allow(clippy::cast_precision_loss, reason = "human-readable byte display")]
fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.2} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests;
