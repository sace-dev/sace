use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use super::transport::Endpoint;

/// Default `--poison-pct`: share of iterations that stage a deliberately broken edit.
pub const DEFAULT_POISON_PCT: u8 = 15;

/// Default `--conflict-pct`: share of valid commits that also write the shared symbol.
pub const DEFAULT_CONFLICT_PCT: u8 = 10;

/// Default `--branch`: the scratch ref every virtual agent commits to.
pub const DEFAULT_BRANCH: &str = "hammer-bench";

/// Concurrent `initialize` handshakes (below the 128-deep macOS listen backlog).
pub(super) const CONNECT_CONCURRENCY: usize = 64;

/// Largest response body the client buffers.
pub(super) const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Latency samples kept per lane (a ring buffer beyond this).
pub(super) const MAX_LATENCY_SAMPLES: usize = 200_000;

/// Violation and error messages kept verbatim in the report.
pub(super) const MAX_SAMPLES_KEPT: usize = 32;

/// Upper bound on one honored `Retry-After`.
pub(super) const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

/// Attempts for transport failures, timeouts and lost sessions.
pub(super) const TRANSPORT_ATTEMPTS: u32 = 8;

/// Attempts for `429` / `503` answers.
pub(super) const RATE_LIMIT_ATTEMPTS: u32 = 60;

/// Attempts for `409` (tx busy, or the same `Idempotency-Key` still executing).
pub(super) const BUSY_ATTEMPTS: u32 = 10;

/// `mixed` mode runs `--test-cmd` every this many iterations.
pub(super) const TEST_EVERY: u64 = 5;

/// Commit cycles also call `diff_tx` every this many iterations.
pub(super) const DIFF_EVERY: u64 = 3;

/// Pause between `restart-check` iterations, so a restart window spans many probes.
pub(super) const RESTART_CHECK_PACE: Duration = Duration::from_millis(250);

/// Extra time past the run deadline before still-running agents are aborted.
pub(super) const GRACE: Duration = Duration::from_secs(30);

/// Longest accepted `--duration-secs` (30 days).
pub(super) const MAX_DURATION: Duration = Duration::from_hours(30 * 24);

/// Display name of the symbol conflicting agents all write.
pub(super) const SHARED_SYMBOL: &str = "hammer_shared";

/// Prefix of every per-agent symbol name (`hammer_a0007`).
pub(super) const AGENT_PREFIX: &str = "hammer_a";

/// Commit cycles stage one mid-file `create_symbol` when `iteration % HELPER_EVERY == 1`.
pub(super) const HELPER_EVERY: u64 = 4;

/// Mid-file helpers one agent creates at most (bounds file growth over a long soak).
pub(super) const MAX_HELPERS_PER_AGENT: u64 = 32;

/// Spacing of the `/metrics` RSS samples (the server refreshes them at most once a second).
pub(super) const METRICS_SAMPLE_EVERY: Duration = Duration::from_secs(1);

/// Symbols per `read_symbols` call of the post-run read-back.
pub(super) const READBACK_CHUNK: usize = 64;

/// Workload shape of one hammer run (`--mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HammerMode {
    /// Fast reads, valid commits, poison edits, shared-symbol conflicts and optional tests.
    Mixed,
    /// Fast AST reads only.
    FastOnly,
    /// Valid commits only (with `--conflict-pct` shared-symbol conflicts).
    CommitStorm,
    /// `run_tests` of `--test-cmd` only.
    TestStorm,
    /// Every commit attempt is a deliberately broken edit.
    PoisonCommits,
    /// Paced reads and commits that track sessions across a server restart.
    RestartCheck,
}

impl HammerMode {
    /// The `--mode` spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mixed => "mixed",
            Self::FastOnly => "fast-only",
            Self::CommitStorm => "commit-storm",
            Self::TestStorm => "test-storm",
            Self::PoisonCommits => "poison-commits",
            Self::RestartCheck => "restart-check",
        }
    }

    /// Whether agents of this mode commit (and so need their own symbol and the shared one).
    pub(super) const fn commits(self) -> bool {
        !matches!(self, Self::FastOnly | Self::TestStorm)
    }
}

impl FromStr for HammerMode {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mixed" => Ok(Self::Mixed),
            "fast-only" | "fast" => Ok(Self::FastOnly),
            "commit-storm" => Ok(Self::CommitStorm),
            "test-storm" => Ok(Self::TestStorm),
            "poison-commits" | "poison" => Ok(Self::PoisonCommits),
            "restart-check" => Ok(Self::RestartCheck),
            other => Err(format!(
                "unknown --mode `{other}` (mixed | fast-only | commit-storm | test-storm | \
                 poison-commits | restart-check)"
            )),
        }
    }
}

/// Language of the agents' scratch files (`--lang`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HammerLang {
    /// `.py` files, routed to SACE's built-in Python adapter.
    Python,
    /// `.rs` files, routed to the Rust adapter sidecar (`adapters/rs`).
    Rust,
    /// `.ts` files, routed to the built-in Oxc TypeScript adapter.
    TypeScript,
}

impl HammerLang {
    /// The `--lang` spelling, also the adapter language passed to `create_container`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
        }
    }

    /// File extension of the agents' scratch files.
    pub(super) const fn extension(self) -> &'static str {
        match self {
            Self::Python => "py",
            Self::Rust => "rs",
            Self::TypeScript => "ts",
        }
    }

    /// A valid function `name` returning `value`; a non-empty `note` becomes a trailing comment.
    pub(super) fn function(self, name: &str, value: u64, note: &str) -> String {
        let note = match (self, note.is_empty()) {
            (_, true) => String::new(),
            (Self::Python, false) => format!("  # {note}"),
            (Self::Rust | Self::TypeScript, false) => format!(" // {note}"),
        };
        match self {
            Self::Python => format!("def {name}():\n    return {value}{note}\n"),
            Self::Rust => format!("pub fn {name}() -> u64 {{\n    return {value};{note}\n}}\n"),
            Self::TypeScript => {
                format!("export function {name}(): number {{\n  return {value};{note}\n}}\n")
            }
        }
    }

    /// A deliberately broken body for `name` (a malformed signature, a missing colon or an
    /// unclosed block, or a mis-indented body or dangling operator), chosen by `roll`.
    pub(super) fn poison(self, name: &str, roll: u64) -> String {
        match (self, roll % 3) {
            (Self::Python, 0) => format!("def {name}(:\n    return 1\n"),
            (Self::Python, 1) => format!("def {name}()\n    return 1\n"),
            (Self::Python, _) => format!("def {name}():\nreturn 1\n"),
            (Self::Rust, 0) => format!("pub fn {name}( -> u64 {{\n    return 1;\n}}\n"),
            (Self::Rust, 1) => format!("pub fn {name}() -> u64 {{\n    return 1;\n"),
            (Self::Rust, _) => format!("pub fn {name}() -> u64 {{\n    return 1 +;\n}}\n"),
            (Self::TypeScript, 0) => {
                format!("export function {name}(: number {{\n  return 1;\n}}\n")
            }
            (Self::TypeScript, 1) => format!("export function {name}(): number {{\n  return 1;\n"),
            (Self::TypeScript, _) => {
                format!("export function {name}(): number {{\n  return 1 +;\n}}\n")
            }
        }
    }
}

impl FromStr for HammerLang {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "python" | "py" => Ok(Self::Python),
            "rust" | "rs" => Ok(Self::Rust),
            "typescript" | "ts" => Ok(Self::TypeScript),
            other => Err(format!(
                "unknown --lang `{other}` (python | rust | typescript)"
            )),
        }
    }
}

/// One hammer run's configuration (the parsed `sace-hammer` command line).
#[derive(Clone)]
pub struct HammerConfig {
    /// Server base URL (`http://host:port` or `https://host:port`); a URL already ending in
    /// `/v1/repos/{repo}/mcp` is used verbatim.
    pub url: String,
    /// Repo id served by the server.
    pub repo: String,
    /// Bearer tokens, assigned to virtual agents round-robin. The server caps MCP sessions per
    /// agent identity, so runs far beyond 500 agents want several tokens.
    pub tokens: Vec<String>,
    /// PEM bundle of trusted CA certificates (required for `https://`).
    pub ca_pem: Option<PathBuf>,
    /// Concurrent virtual agents (one Tokio task each).
    pub agents: usize,
    /// Wall-clock run length (`0` = until `max_iterations`).
    pub duration: Duration,
    /// Stop every agent after this many iterations (`None` = run until `duration`).
    pub max_iterations: Option<u64>,
    /// Scratch ref every agent commits to.
    pub branch: String,
    /// Create `branch` from `base_ref` first (an existing branch is reused).
    pub create_branch: bool,
    /// Ref a created `branch` forks from (`main`, `origin-main`, ...).
    pub base_ref: String,
    /// Workload shape.
    pub mode: HammerMode,
    /// Share (0..=100) of iterations that stage a deliberately broken edit.
    pub poison_pct: u8,
    /// Share (0..=100) of valid commits that also write the shared symbol.
    pub conflict_pct: u8,
    /// `run_tests` command and arguments (no shell).
    pub test_cmd: Option<Vec<String>>,
    /// Replay every n-th landed commit of an agent with its `Idempotency-Key` (`0` = never).
    pub replay_every: u64,
    /// Repo directory the agents' scratch files live in.
    pub scratch_dir: String,
    /// Language of the agents' scratch files (`.py`, `.rs` or `.ts`).
    pub lang: HammerLang,
    /// Per-request timeout.
    pub request_timeout: Duration,
    /// Seed of the per-agent dice (poison / conflict rolls).
    pub seed: u64,
    /// Print the report as JSON instead of the human scorecard.
    pub json: bool,
    /// Print the report as a Markdown scorecard instead of the human one.
    pub markdown: bool,
    /// `sace-server` process id: peak RSS from `/proc/<pid>/status` `VmHWM` and bytes written
    /// from `/proc/<pid>/io` `write_bytes` (Linux).
    pub server_pid: Option<u32>,
    /// Server data directory: `SQLite` (`*.db`, `*.db-wal`, ...) growth stands in for bytes
    /// written when `/proc/<pid>/io` is unavailable.
    pub data_dir: Option<PathBuf>,
    /// FAIL when the `commit` lane's p95 latency exceeds this many milliseconds.
    pub max_commit_p95_ms: Option<f64>,
    /// FAIL when the server's peak RSS exceeds this many MiB.
    pub max_rss_mb: Option<f64>,
    /// FAIL when the server's disk bytes written per landed commit exceed this many KiB.
    pub max_disk_kb_per_commit: Option<f64>,
}

impl Default for HammerConfig {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:8443".to_string(),
            repo: String::new(),
            tokens: Vec::new(),
            ca_pem: None,
            agents: 100,
            duration: Duration::from_mins(1),
            max_iterations: None,
            branch: DEFAULT_BRANCH.to_string(),
            create_branch: false,
            base_ref: "main".to_string(),
            mode: HammerMode::Mixed,
            poison_pct: DEFAULT_POISON_PCT,
            conflict_pct: DEFAULT_CONFLICT_PCT,
            test_cmd: None,
            replay_every: 4,
            scratch_dir: "hammer".to_string(),
            lang: HammerLang::Python,
            request_timeout: Duration::from_mins(5),
            seed: 0x5ACE,
            json: false,
            markdown: false,
            server_pid: None,
            data_dir: None,
            max_commit_p95_ms: None,
            max_rss_mb: None,
            max_disk_kb_per_commit: None,
        }
    }
}

impl fmt::Debug for HammerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HammerConfig")
            .field("url", &self.url)
            .field("repo", &self.repo)
            .field("tokens", &format_args!("<{} redacted>", self.tokens.len()))
            .field("agents", &self.agents)
            .field("duration", &self.duration)
            .field("max_iterations", &self.max_iterations)
            .field("branch", &self.branch)
            .field("mode", &self.mode)
            .field("lang", &self.lang)
            .field("poison_pct", &self.poison_pct)
            .field("conflict_pct", &self.conflict_pct)
            .finish_non_exhaustive()
    }
}

/// `sace-hammer --help` text.
pub fn usage() -> &'static str {
    r"usage: sace-hammer --url <http(s)://host:port> --repo <repo> [--token <token>]... [options]

Zero-LLM synthetic load and chaos harness for a live sace-server (MCP Streamable HTTP).

  --url <url>            server base URL (default http://127.0.0.1:8443)
  --repo <repo>          repo id to hammer (required)
  --token <t[,t2]>       bearer token(s), repeatable; falls back to SACE_TOKEN (comma-separated)
  --ca <pem>             CA bundle for https:// endpoints
  --agents <n>           concurrent virtual agents (default 100)
  --duration-secs <s>    run length in seconds (default 60; 0 = until --iterations)
  --iterations <n>       stop each agent after n iterations
  --branch <ref>         scratch branch to commit to (default hammer-bench)
  --create-branch        create --branch from --base-ref first (reuses an existing one)
  --base-ref <ref>       base of --create-branch (default main; e.g. origin-main)
  --mode <mode>          mixed | fast-only | commit-storm | test-storm | poison-commits |
                         restart-check (default mixed)
  --poison-pct <0..100>  share of iterations staging a broken edit (default 15)
  --conflict-pct <0..100> share of commits also writing the shared symbol (default 10)
  --test-cmd <cmd>       run_tests command, e.g. 'cargo test -p sace-model'
  --replay-every <n>     replay every n-th landed commit's Idempotency-Key (default 4, 0 = off)
  --lang <lang>          python | rust | typescript agent files (default python)
  --scratch-dir <dir>    repo directory for the agents' files (default hammer)
  --timeout-secs <s>     per-request timeout (default 300)
  --seed <n>             dice seed (default 23246)
  --json                 print the report as JSON
  --markdown             print the report as a Markdown scorecard

Soak measurements and regression thresholds:
  --server-pid <pid>     server process: peak RSS (VmHWM) and bytes written (/proc, Linux);
                         without it peak RSS is the max sampled /metrics sace_process_rss_bytes
  --data-dir <dir>       server data dir: SQLite file growth when /proc/<pid>/io is unreadable
  --max-commit-p95-ms <ms>       FAIL when the commit p95 latency exceeds <ms>
  --max-rss-mb <mb>              FAIL when the server's peak RSS exceeds <mb> MiB
  --max-disk-kb-per-commit <kb>  FAIL when disk bytes written per landed commit exceed <kb> KiB
  (a threshold whose value could not be measured FAILs too)

Exit status: 0 = PASS, 1 = FAIL (an invariant was violated, a landed write was lost on the
read-back, a regression threshold was breached or nothing landed), 2 = usage error."
}

/// Parse `sace-hammer` arguments (program name excluded). `env_token` is `SACE_TOKEN`, used when
/// no `--token` is given. `--flag value` and `--flag=value` are both accepted.
pub fn parse_args<I>(args: I, env_token: Option<String>) -> Result<HammerConfig, String>
where
    I: IntoIterator<Item = String>,
{
    let mut cfg = HammerConfig::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let inline = arg
            .split_once('=')
            .filter(|(flag, _)| flag.starts_with("--"))
            .map(|(flag, value)| (flag.to_string(), value.to_string()));
        let (flag, inline) = match inline {
            Some((flag, value)) => (flag, Some(value)),
            None => (arg, None),
        };
        apply_flag(&mut cfg, &flag, inline.as_deref(), &mut args)?;
    }
    finish_config(cfg, env_token)
}

/// Apply one command-line flag; `inline` is the `--flag=value` value, else the value is taken
/// from `rest`.
fn apply_flag(
    cfg: &mut HammerConfig,
    flag: &str,
    inline: Option<&str>,
    rest: &mut dyn Iterator<Item = String>,
) -> Result<(), String> {
    let mut value = || {
        inline
            .map(str::to_string)
            .or_else(|| rest.next())
            .ok_or_else(|| format!("`{flag}` needs a value"))
    };
    match flag {
        "--url" => cfg.url = value()?,
        "--repo" => cfg.repo = value()?,
        "--token" => cfg.tokens.extend(split_list(&value()?)),
        "--ca" | "--ca-pem" => cfg.ca_pem = Some(PathBuf::from(value()?)),
        "--agents" => cfg.agents = parse_number(flag, &value()?)?,
        "--duration-secs" => cfg.duration = Duration::from_secs(parse_number(flag, &value()?)?),
        "--iterations" => cfg.max_iterations = Some(parse_number(flag, &value()?)?),
        "--branch" => cfg.branch = value()?,
        "--create-branch" => cfg.create_branch = true,
        "--base-ref" => cfg.base_ref = value()?,
        "--mode" => cfg.mode = value()?.parse()?,
        "--poison-pct" => cfg.poison_pct = parse_pct(flag, &value()?)?,
        "--conflict-pct" => cfg.conflict_pct = parse_pct(flag, &value()?)?,
        "--test-cmd" => {
            let words: Vec<String> = value()?.split_whitespace().map(str::to_string).collect();
            if words.is_empty() {
                return Err("`--test-cmd` needs a command".to_string());
            }
            cfg.test_cmd = Some(words);
        }
        "--replay-every" => cfg.replay_every = parse_number(flag, &value()?)?,
        "--scratch-dir" => cfg.scratch_dir = value()?.trim_matches('/').to_string(),
        "--timeout-secs" => {
            cfg.request_timeout = Duration::from_secs(parse_number(flag, &value()?)?);
        }
        "--seed" => cfg.seed = parse_number(flag, &value()?)?,
        "--lang" => cfg.lang = value()?.parse()?,
        "--json" => cfg.json = true,
        "--markdown" => cfg.markdown = true,
        "--server-pid" => cfg.server_pid = Some(parse_number(flag, &value()?)?),
        "--data-dir" => cfg.data_dir = Some(PathBuf::from(value()?)),
        "--max-commit-p95-ms" => cfg.max_commit_p95_ms = Some(parse_limit(flag, &value()?)?),
        "--max-rss-mb" => cfg.max_rss_mb = Some(parse_limit(flag, &value()?)?),
        "--max-disk-kb-per-commit" => {
            cfg.max_disk_kb_per_commit = Some(parse_limit(flag, &value()?)?);
        }
        "-h" | "--help" => return Err(usage().to_string()),
        other => return Err(format!("unknown argument `{other}` (see --help)")),
    }
    Ok(())
}

/// Validate a parsed configuration and fill `tokens` from `env_token` when no `--token` was given.
fn finish_config(mut cfg: HammerConfig, env_token: Option<String>) -> Result<HammerConfig, String> {
    if cfg.tokens.is_empty()
        && let Some(env) = env_token
    {
        cfg.tokens.extend(split_list(&env));
    }
    if cfg.tokens.is_empty() {
        return Err("missing --token (or the SACE_TOKEN environment variable)".to_string());
    }
    if cfg.repo.trim().is_empty() {
        return Err("missing --repo".to_string());
    }
    if cfg.agents == 0 {
        return Err("--agents must be at least 1".to_string());
    }
    if cfg.branch.trim().is_empty() || cfg.scratch_dir.is_empty() {
        return Err("--branch and --scratch-dir must not be empty".to_string());
    }
    if cfg.mode == HammerMode::TestStorm && cfg.test_cmd.is_none() {
        return Err("--mode test-storm needs --test-cmd".to_string());
    }
    if cfg.duration.is_zero() && cfg.max_iterations.is_none() {
        return Err("--duration-secs must be > 0 unless --iterations is given".to_string());
    }
    if cfg.json && cfg.markdown {
        return Err("--json and --markdown are mutually exclusive".to_string());
    }
    if cfg.request_timeout.is_zero() {
        return Err("--timeout-secs must be > 0".to_string());
    }
    cfg.duration = cfg.duration.min(MAX_DURATION);
    Endpoint::parse(&cfg.url, &cfg.repo)?;
    Ok(cfg)
}

/// Parse a non-negative integer flag value.
fn parse_number<T: FromStr>(flag: &str, raw: &str) -> Result<T, String> {
    raw.trim()
        .parse()
        .map_err(|_| format!("`{flag}` expects a non-negative integer, got `{raw}`"))
}

/// Parse a percentage flag value (`0..=100`).
fn parse_pct(flag: &str, raw: &str) -> Result<u8, String> {
    let pct: u8 = parse_number(flag, raw)?;
    if pct > 100 {
        return Err(format!("`{flag}` must be within 0..=100, got {pct}"));
    }
    Ok(pct)
}

/// Parse a regression threshold (a finite, non-negative number).
fn parse_limit(flag: &str, raw: &str) -> Result<f64, String> {
    match raw.trim().parse::<f64>() {
        Ok(limit) if limit.is_finite() && limit >= 0.0 => Ok(limit),
        _ => Err(format!(
            "`{flag}` expects a non-negative number, got `{raw}`"
        )),
    }
}

/// Split a comma-separated list, dropping blanks.
fn split_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect()
}
