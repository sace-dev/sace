//! `sace-server` CLI binary (`serve`, `token`, `repo`, `proxy`, `apply-delta`).

use crate::auth::TokenStore;
use crate::registry::{RegistryConfig, RepoRegistry, parse_adapter_specs};
use crate::tls::{TlsConfig, load_server_config, serve_http, serve_https};
use crate::{AppState, ServerConfig, build_router, metrics};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;

/// Entry point for the `sace-server` CLI (`serve`, `token`, `repo`, `proxy`, `apply-delta`,
/// `git`, `doctor`, `upgrade`), shared by both `sace-server` and `sace server`.
pub fn run_server_cli() -> ExitCode {
    // The in-process Rust adapter's direct-`rustc` engine runs THIS executable as Cargo's
    // `RUSTC_WRAPPER` for flag capture: answer that before any argument parsing or runtime.
    if let Some(code) = sace_adapter_rs::rustc_wrapper_entry() {
        std::process::exit(code);
    }
    serve_main()
}

fn serve_main() -> ExitCode {
    crate::tls::install_crypto_provider();
    // Cap Tokio's blocking pool (default is 512 idle threads with multi-MB stacks, issue #301).
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(32)
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("sace-server: failed to build Tokio runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async {
        let raw: Vec<String> = std::env::args().skip(1).collect();
        let raw = if raw.first().is_some_and(|arg| arg == "server") {
            &raw[1..]
        } else {
            &raw
        };
        match run(raw).await {
            Ok(code) => code,
            Err(e) => {
                eprintln!("sace-server: error: {e}");
                ExitCode::FAILURE
            }
        }
    })
}

const USAGE: &str = "\
sace-server <command> [options]\n
Commands:
  serve        Run the multi-repo HTTPS/SGP server
                 --bind <addr:port> (127.0.0.1:8443)  --data-dir <dir> (./sace-data)
                 --cert <pem> --key <pem> [--client-ca <pem>] [--require-pq] | --insecure-http
                 [--lease-ms <ms>] [--workers <n> (cores/2 clamped to 4..=16)]
                 [--adapter-idle-secs <secs> ($SACE_ADAPTER_IDLE_SECS, default 600, 0=off)]
                   Reap unused stdio language adapters after this many seconds
                 [--two-phase-max-symbols <n> (unlimited, 0=off)]
                 [--tx-warn-threshold <n> (20, 0=off): soft advisory once a tx stages >= n items]
                 [--memory-budget-mb <MiB> (min(70% RAM, 80% cgroup memory.max))]: Compile /
                 Test admission budget, auto-throttled by memory pressure; 429 + Retry-After
                 beyond it (reads and edits are never throttled)
                 [--test-slots <n> (cores/4 clamped to 2..=4)]: concurrent Cargo run_tests per
                   repo, each in its own CARGO_TARGET_DIR (non-Cargo runs never wait on them)
                 [--scratch-root <abs dir> ($SACE_SCRATCH_ROOT; Windows: <drive>:\\.sace\\t, else temp)]:
                   where run_tests projections, target dirs and test-slot workspaces live; keep it
                   short on Windows so deep repo paths stay under the 260-char MAX_PATH
                 [--tool-profile <ignored>]: deprecated no-op (server serves direct POST /v1/sgp).
                   per request with ?profile=. Under core|full|graph, hidden tools stay
                   callable; role checks are unchanged
                 [--remote-workers <http(s)://host:port,...> (--worker-token <tok> | $SACE_WORKER_TOKEN)
                   [--worker-ca <pem>] [--worker-generation <n> (1)]
                   [--remote-worker-timeout-ms <ms> (300000)]]:
                   run every Phase 1 validation on stateless remote workers (fail-closed; https:// uses
                   --worker-ca or system CA roots)
                 [--blob-store local|s3 (local, $SACE_BLOB_STORE)]: content-addressed store for
                   large / binary uploads, checked at startup (unreachable = startup fails)
                   local: [--blob-dir <dir> (<data-dir>/blobs, $SACE_BLOB_DIR)]
                   s3:    --s3-endpoint <url> ($SACE_S3_ENDPOINT, e.g. http://127.0.0.1:9100 for RustFS)
                          --s3-access-key <key> ($SACE_S3_ACCESS_KEY)
                          --s3-secret-key <secret> ($SACE_S3_SECRET_KEY, never logged; prefer the env)
                          [--s3-bucket <name> (sace-blobs, $SACE_S3_BUCKET)]
                          [--s3-region <region> (us-east-1, $SACE_S3_REGION)]
                          [--s3-public-endpoint <url> ($SACE_S3_PUBLIC_ENDPOINT)]
                          [--s3-prefix <prefix> ($SACE_S3_PREFIX)]
                          [--s3-create-bucket ($SACE_S3_CREATE_BUCKET=1|true)]
               serve --worker-mode --adapter <spec>... (--worker-token <tok> | $SACE_WORKER_TOKEN)
                 [--root <path>] [--bind <addr:port> (127.0.0.1:8444)] [--worker-generation <n> (1)]
                 (--cert <pem> --key <pem> [--client-ca <pem>] [--require-pq] | --insecure-http):
                   stateless remote compiler worker (POST /v1/worker/validate, GET /v1/worker/health)
  token        Mint, list, or revoke scoped Bearer tokens
                 token create --data-dir <dir> --agent <id> --role read|commit|admin --repo <id|*>...
                   [--allow-path <GLOB>]... [--deny-path <GLOB>]... [--allow-protected]
                   read: graph queries; commit (alias agent): + stage, commit, run_tests, PR export,
                   REST git pull (branch creation requires admin or [policy.branches] opt-in);
                   admin: + branches, host-path tools (pull_from_git, export_git, sync_from_git,
                   slice_pr, gc_sweep) and repo / adapter administration
                 token list   --data-dir <dir>
                 token revoke --data-dir <dir> <token_id>
  repo         Register, list, inspect, pin, or add adapters to repositories
                 repo register --data-dir <dir> --id <repo> [--root <path>]
                               [--adapter <spec>]... [--no-default-text] [--import [--agent <id>]] [--no-pin]
                               defaults to text=builtin:** for unadapted text files,
                               unless a text route is supplied or --no-default-text is set
                 repo add-adapter --data-dir <dir> --id <repo> --adapter <spec> [--adapter <spec>]...
                               [--no-promote] [--agent <id>] [--no-pin]
                               register adapter(s) on a live repo and promote matching containers
                               on `main` in place (byte-exact gate, fail-closed, one commit)
                 repo list     --data-dir <dir>
                 repo show     --data-dir <dir> --id <repo>
                               the repo's adapters with their pinned bundle hash and pin state
                 repo config check <file> [--local] [--data-dir <dir> --id <repo>]
                               validate a sace.toml draft (or, with --local, a local.toml); with
                               --id also against the repo's `main` snapshot, local values and
                               host checkout. Exits 1 when it is invalid
                 repo config show --data-dir <dir> --id <repo>
                               the repo's committed sace.toml (read from `main`), its local.toml
                               and what they report
                 repo pin      --data-dir <dir> --id <repo> [--language <lang>]...
                               (re-)pin stdio adapters from their source commands: the explicit
                               step that promotes a rebuilt adapter; a running `serve` hot-swaps
               stdio adapters are pinned into <dir>/adapters/<lang>@<hash>/ at register /
               add-adapter time and run from there (--no-pin runs the source path directly)
               <spec> = lang=builtin | lang=program[,arg...] | lang=[\"program\",\"arg\",...]
  apply-delta  Fetch and overlay a tx/snapshot delta inside a VM
                 apply-delta --url <https://.../delta> (--token <tok> | $SACE_TOKEN) --out <dir>
                             [--ca <pem>] [--max-retries <n>]
  git          Git sync status / pull against a running `serve` (Bearer auth)
                 git status --url <http(s)://host:port> --repo <id> (--token <tok> | $SACE_TOKEN)
                            [--target-ref main] [--tracking-ref origin-main] [--ca <pem>]
                            [--max-retries <n> (3)]
                 git pull   --url <http(s)://host:port> --repo <id> (--token <tok> | $SACE_TOKEN)
                            [--remote origin] [--branch main] [--tracking-ref origin-main]
                            [--target-ref main] [--from <sha>] [--no-fetch] [--ca <pem>]
                            [--max-retries <n> (0)]
                   exits 2 (conflicting symbol_ids on stderr) when the pull did not merge
  doctor       End-to-end health check of a running server, for agents to gate on
                 doctor --runtime --url <http(s)://host:port> --repo <id> (--token <tok> | $SACE_TOKEN)
                        [--ca <pem>] [--data-dir <server data dir>] [--min-role read|commit|admin (read)]
                        [--target-ref main] [--tracking-ref origin-main] [--remote origin]
                        [--test-command <program> [--test-arg <arg>]... (git --version) | --no-run-tests]
                        [--timeout-ms <ms> (30000)] [--run-tests-timeout-ms <ms> (300000)] [--json]
                   checks server, sgp (direct POST /v1/repos/<repo>/sgp), token, git, repo_root, adapters, run_tests;
                   one line per check with a fix hint (or --json); exits 1 if any check FAILs
  upgrade      Upgrade a running server in one command, rolling back on failure
                 upgrade --from <new binary> --data-dir <dir> --url <http(s)://host:port>
                         --repo <id> (--token <tok> | $SACE_TOKEN) [--ca <pem>]
                         [--binary <installed binary> (this executable)]
                         [--restart-command <program> [--restart-arg <arg>]... (the recorded serve
                          argv and environment; `sace service` servers restart through it)]
                         [--stop-command <program> [--stop-arg <arg>]...: stop through another
                          supervisor (systemd, launchd, ...); needs --restart-command]
                         [--pid <running server pid> (from <dir>/serve.json)]
                         [--stop-timeout-ms <ms> (20000)] [--start-timeout-ms <ms> (60000)]
                         [--min-role read|commit|admin] [--test-command <program> [--test-arg <arg>]...
                         | --no-run-tests] [--run-tests-timeout-ms <ms> (300000)]
                         [--stop-stale-proxies] [--force] [--json]
                   stop -> back up DBs -> swap binary (rename, then copy) -> restart -> smoke test
                   (doctor checks) -> report stale proxies; restores the old binary and data if the
                   new server fails to start or the smoke test fails; exits 1 unless upgraded";

/// Token store file inside `--data-dir`, shared by `serve` and `token ...`.
const TOKENS_FILE: &str = "tokens.json";

/// Token mutations are persisted to disk; a running `serve` live-reloads `tokens.json`.
const RESTART_NOTE: &str = "sace-server: note: a running `serve` picks up token changes (incl. \
     revocations) within a few seconds, or at once via `POST /v1/admin/reload`";

/// How often `serve` reaps expired transaction leases (durable rows AND SGP engine txs).
const REAP_INTERVAL: Duration = Duration::from_secs(5);

/// How often `serve` checks `tokens.json` / `registry.json` for out-of-process edits.
const RELOAD_INTERVAL: Duration = Duration::from_secs(2);

/// A user-facing CLI failure (printed as `sace-server: error: ...`, exit code 1).
#[derive(Debug)]
struct CliError(String);

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn err<T>(msg: impl Into<String>) -> Result<T, CliError> {
    Err(CliError(msg.into()))
}

// `CliError` deliberately does not implement `Error`, so this blanket impl is coherent.
impl<E: std::error::Error> From<E> for CliError {
    fn from(e: E) -> Self {
        Self(e.to_string())
    }
}

/// Parsed `--flag value` / `--flag=value` options (repeatable) plus positional arguments.
#[derive(Debug, Default)]
struct Args {
    opts: BTreeMap<String, Vec<String>>,
    flags: Vec<String>,
    positional: Vec<String>,
}

impl Args {
    /// Parse `raw`; `bool_flags` lists the options that take no value.
    fn parse(raw: &[String], bool_flags: &[&str], value_opts: &[&str]) -> Result<Self, CliError> {
        let mut args = Self::default();
        let mut iter = raw.iter();
        while let Some(arg) = iter.next() {
            let Some(name) = arg.strip_prefix("--") else {
                args.positional.push(arg.clone());
                continue;
            };
            let (name, inline) = match name.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (name, None),
            };
            if bool_flags.contains(&name) {
                if inline.is_some() {
                    return err(format!("--{name} takes no value"));
                }
                args.flags.push(name.to_string());
            } else if value_opts.contains(&name) {
                let value = match inline {
                    Some(v) => v,
                    None => iter
                        .next()
                        .cloned()
                        .ok_or_else(|| CliError(format!("--{name} requires a value")))?,
                };
                args.opts.entry(name.to_string()).or_default().push(value);
            } else {
                return err(format!("unknown option --{name}"));
            }
        }
        Ok(args)
    }

    fn opt(&self, name: &str) -> Option<&str> {
        self.opts
            .get(name)
            .and_then(|v| v.last())
            .map(String::as_str)
    }

    fn required(&self, name: &str) -> Result<&str, CliError> {
        self.opt(name)
            .ok_or_else(|| CliError(format!("missing required --{name}")))
    }

    fn all(&self, name: &str) -> Vec<String> {
        self.opts.get(name).cloned().unwrap_or_default()
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }

    fn data_dir(&self) -> PathBuf {
        PathBuf::from(self.opt("data-dir").unwrap_or("./sace-data"))
    }

    fn parsed<T: std::str::FromStr>(&self, name: &str, default: T) -> Result<T, CliError> {
        self.opt(name).map_or(Ok(default), |raw| {
            raw.parse()
                .map_err(|_| CliError(format!("invalid --{name} `{raw}`")))
        })
    }

    fn no_positional(&self, cmd: &str) -> Result<(), CliError> {
        match self.positional.first() {
            Some(extra) => err(format!("unexpected argument `{extra}` for `{cmd}`")),
            None => Ok(()),
        }
    }
}

fn print_json(value: &serde_json::Value) -> Result<(), CliError> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
        () = crate::service::wait_for_shutdown() => {},
        () = managed_shutdown() => {}
    }
    eprintln!("sace-server: shutdown signal received, draining connections");
}

fn tls_from_args(args: &Args) -> Result<Option<TlsConfig>, CliError> {
    let cert = args.opt("cert");
    let key = args.opt("key");
    let client_ca = args.opt("client-ca").map(PathBuf::from);
    let require_pq = args.flag("require-pq");
    if args.flag("insecure-http") {
        if cert.is_some() || key.is_some() || client_ca.is_some() || require_pq {
            return err("--insecure-http conflicts with --cert/--key/--client-ca/--require-pq");
        }
        return Ok(None);
    }
    match (cert, key) {
        (Some(cert), Some(key)) => Ok(Some(TlsConfig {
            cert_pem: PathBuf::from(cert),
            key_pem: PathBuf::from(key),
            client_ca_pem: client_ca,
            require_pq,
        })),
        _ => err(
            "serve requires --cert and --key (TLS), or --insecure-http for plain HTTP behind a \
             TLS-terminating proxy / local dev",
        ),
    }
}

/// `serve`'s [`ServerConfig`]: every flag overrides [`ServerConfig::default`] verbatim. Without
/// `--workers`, the per-repo compiler pool is sized for this host by
/// [`crate::default_compiler_workers`], and Cargo `run_tests` slots by
/// [`crate::default_test_slots`].
fn serve_config(args: &Args) -> Result<ServerConfig, CliError> {
    for flag in ["group-commit-window-ms", "group-commit-max-batch"] {
        if args.opt(flag).is_some() {
            return err(format!(
                "--{flag} is not yet supported: group commit live wiring is not yet enabled on \
                 `sace-server serve` (see issue #102)"
            ));
        }
    }
    let defaults = ServerConfig::default();
    let lease_ms: u64 = args.parsed("lease-ms", defaults.default_lease_ms)?;
    let workers: usize = args.parsed("workers", defaults.compiler_workers_per_repo)?;
    let test_slots: usize = args.parsed("test-slots", defaults.test_slots_per_repo)?;
    let adapter_idle_secs = if args.opt("adapter-idle-secs").is_some() {
        args.parsed("adapter-idle-secs", defaults.adapter_idle_secs)?
    } else {
        match std::env::var("SACE_ADAPTER_IDLE_SECS") {
            Ok(raw) => raw.parse().map_err(|_| {
                CliError("SACE_ADAPTER_IDLE_SECS must be a non-negative integer".to_owned())
            })?,
            Err(std::env::VarError::NotPresent) => defaults.adapter_idle_secs,
            Err(error) => return err(format!("cannot read SACE_ADAPTER_IDLE_SECS: {error}")),
        }
    };
    let memory_budget_mb = match args.opt("memory-budget-mb") {
        None => None,
        Some(raw) => match raw.trim().parse::<u64>() {
            Ok(mb) if mb > 0 => Some(mb),
            _ => {
                return err(format!(
                    "--memory-budget-mb must be a positive number of MiB, got `{raw}`"
                ));
            }
        },
    };
    if lease_ms == 0 || workers == 0 || test_slots == 0 {
        return err("--lease-ms, --workers and --test-slots must be greater than zero");
    }
    if let Some(profile) = args.opt("tool-profile") {
        eprintln!(
            "sace-server: warning: --tool-profile {profile} is deprecated and ignored (server serves direct POST /v1/sgp only)"
        );
    } else if std::env::var("SACE_TOOL_PROFILE").is_ok_and(|v| !v.trim().is_empty()) {
        eprintln!(
            "sace-server: warning: SACE_TOOL_PROFILE is deprecated and ignored (server serves direct POST /v1/sgp only)"
        );
    }
    let remote_urls: Vec<String> = args
        .all("remote-workers")
        .iter()
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_string)
        .collect();
    let worker_ca = match args.opt("worker-ca") {
        Some(raw) if raw.trim().is_empty() => {
            return err("--worker-ca must be a non-empty path to a PEM CA bundle");
        }
        Some(raw) => Some(PathBuf::from(raw)),
        None => None,
    };
    if worker_ca.is_some() && remote_urls.is_empty() {
        return err("--worker-ca requires --remote-workers");
    }
    let remote_workers = if remote_urls.is_empty() {
        None
    } else {
        let timeout_ms: u64 = args.parsed(
            "remote-worker-timeout-ms",
            crate::remote_worker::DEFAULT_REMOTE_WORKER_TIMEOUT_MS,
        )?;
        Some(Arc::new(crate::remote_worker::RemoteWorkerPool::with_ca(
            &remote_urls,
            worker_token_arg(args)?,
            args.parsed("worker-generation", 1u64)?,
            Duration::from_millis(timeout_ms),
            worker_ca.as_deref(),
        )?))
    };
    let data_dir = args.data_dir();
    let blob_store = blob_store_config(args, &data_dir, &|var| std::env::var(var).ok())?;
    Ok(ServerConfig {
        bind_addr: args.opt("bind").unwrap_or(&defaults.bind_addr).to_string(),
        data_dir,
        default_lease_ms: lease_ms,
        compiler_workers_per_repo: workers,
        adapter_idle_secs,
        two_phase_max_symbols: args
            .parsed("two-phase-max-symbols", defaults.two_phase_max_symbols)?,
        tx_warn_threshold: args.parsed("tx-warn-threshold", defaults.tx_warn_threshold)?,
        test_slots_per_repo: test_slots,
        memory_budget_mb,
        remote_workers,
        blob_store: Some(blob_store),
        ..defaults
    })
}

/// The remote-worker bearer token: `--worker-token`, else `$SACE_WORKER_TOKEN` (non-empty).
fn worker_token_arg(args: &Args) -> Result<String, CliError> {
    let token = args
        .opt("worker-token")
        .map(str::to_string)
        .or_else(|| std::env::var("SACE_WORKER_TOKEN").ok())
        .unwrap_or_default();
    if token.is_empty() {
        return err(
            "--remote-workers / --worker-mode need --worker-token <tok> (or $SACE_WORKER_TOKEN)",
        );
    }
    Ok(token)
}

/// Actionable startup error for a blob store that cannot be built or is not ready.
fn blob_store_not_ready(
    config: &crate::blob_store::BlobStoreConfig,
    error: &crate::blob_store::BlobError,
) -> CliError {
    use crate::blob_store::BlobStoreConfig;
    let hint = match config {
        BlobStoreConfig::Local { .. } => {
            "check that the directory is writable or pass --blob-dir <dir>"
        }
        BlobStoreConfig::S3(_) => {
            "check that the endpoint is reachable (is RustFS / MinIO running?), the access / secret \
             key are valid and the bucket exists (or pass --s3-create-bucket)"
        }
    };
    CliError(format!(
        "blob store {} is not ready: {error}; {hint}",
        describe_blob_store(config)
    ))
}

/// One-line, credential-free description of a blob store for startup logs and errors.
fn describe_blob_store(config: &crate::blob_store::BlobStoreConfig) -> String {
    use crate::blob_store::BlobStoreConfig;
    match config {
        BlobStoreConfig::Local { root } => format!("local (dir {})", root.display()),
        BlobStoreConfig::S3(s3) => {
            let prefix = if s3.prefix.is_empty() {
                String::new()
            } else {
                format!(", prefix {}", s3.prefix)
            };
            format!(
                "s3 (endpoint {}, bucket {}, region {}{prefix}{})",
                s3.endpoint,
                s3.bucket,
                s3.region,
                if s3.create_bucket {
                    ", create-bucket"
                } else {
                    ""
                },
            )
        }
    }
}

/// `serve`'s blob store (#177): each `--blob-store` / `--blob-dir` / `--s3-*` flag wins over its
/// `$SACE_*` variable, which wins over the default. `env` is injected so tests never touch the
/// process environment. `--blob-store s3` without an endpoint, access key or secret key is
/// refused; the error names the missing flags, never a secret value.
fn blob_store_config(
    args: &Args,
    data_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<crate::blob_store::BlobStoreConfig, CliError> {
    use crate::blob_store::{BlobStoreConfig, S3Config};
    let value = |flag: &str, var: &str| -> Option<String> {
        let given = args.opt(flag).map(str::to_string).or_else(|| env(var))?;
        let trimmed = given.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };
    let kind = value("blob-store", "SACE_BLOB_STORE").unwrap_or_else(|| "local".to_string());
    match kind.to_ascii_lowercase().as_str() {
        "local" => Ok(BlobStoreConfig::Local {
            root: value("blob-dir", "SACE_BLOB_DIR")
                .map_or_else(|| data_dir.join("blobs"), PathBuf::from),
        }),
        "s3" => {
            let endpoint = value("s3-endpoint", "SACE_S3_ENDPOINT");
            let access_key = value("s3-access-key", "SACE_S3_ACCESS_KEY");
            let secret_key = value("s3-secret-key", "SACE_S3_SECRET_KEY");
            let missing: Vec<&str> = [
                (
                    endpoint.is_none(),
                    "--s3-endpoint <url> ($SACE_S3_ENDPOINT)",
                ),
                (
                    access_key.is_none(),
                    "--s3-access-key <key> ($SACE_S3_ACCESS_KEY)",
                ),
                (
                    secret_key.is_none(),
                    "--s3-secret-key <secret> ($SACE_S3_SECRET_KEY)",
                ),
            ]
            .into_iter()
            .filter_map(|(absent, hint)| absent.then_some(hint))
            .collect();
            let (Some(endpoint), Some(access_key), Some(secret_key)) =
                (endpoint, access_key, secret_key)
            else {
                return err(format!("--blob-store s3 needs {}", missing.join(", ")));
            };
            let env_create = match env("SACE_S3_CREATE_BUCKET") {
                None => false,
                Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                    "" | "0" | "false" | "no" | "off" => false,
                    "1" | "true" | "yes" | "on" => true,
                    _ => {
                        return err(format!(
                            "$SACE_S3_CREATE_BUCKET must be 1|true or 0|false, got `{raw}`"
                        ));
                    }
                },
            };
            Ok(BlobStoreConfig::S3(S3Config {
                endpoint,
                public_endpoint: value("s3-public-endpoint", "SACE_S3_PUBLIC_ENDPOINT"),
                bucket: value("s3-bucket", "SACE_S3_BUCKET")
                    .unwrap_or_else(|| "sace-blobs".to_string()),
                region: value("s3-region", "SACE_S3_REGION")
                    .unwrap_or_else(|| "us-east-1".to_string()),
                access_key,
                secret_key,
                create_bucket: args.flag("s3-create-bucket") || env_create,
                prefix: value("s3-prefix", "SACE_S3_PREFIX").unwrap_or_default(),
            }))
        }
        other => err(format!(
            "--blob-store / $SACE_BLOB_STORE must be `local` or `s3`, got `{other}`"
        )),
    }
}

/// `serve`'s value options for the content-addressed blob store (#177); `--s3-create-bucket` is
/// its only boolean flag.
const BLOB_STORE_OPTS: &[&str] = &[
    "blob-store",
    "blob-dir",
    "s3-endpoint",
    "s3-public-endpoint",
    "s3-bucket",
    "s3-region",
    "s3-access-key",
    "s3-secret-key",
    "s3-prefix",
];

async fn cmd_serve(raw: &[String]) -> Result<(), CliError> {
    // Before anything slow: a launcher that exits meanwhile would reparent this process.
    let supervisor = crate::service::supervisor();
    let value_opts: Vec<&str> = [
        "bind",
        "data-dir",
        "cert",
        "key",
        "client-ca",
        "lease-ms",
        "workers",
        "adapter-idle-secs",
        "two-phase-max-symbols",
        "tx-warn-threshold",
        "test-slots",
        "scratch-root",
        "tool-profile",
        "memory-budget-mb",
        "group-commit-window-ms",
        "group-commit-max-batch",
        "remote-workers",
        "remote-worker-timeout-ms",
        "worker-token",
        "worker-ca",
        "worker-generation",
        "adapter",
        "root",
    ]
    .into_iter()
    .chain(BLOB_STORE_OPTS.iter().copied())
    .collect();
    let args = Args::parse(
        raw,
        &[
            "insecure-http",
            "require-pq",
            "worker-mode",
            "s3-create-bucket",
        ],
        &value_opts,
    )?;
    args.no_positional("serve")?;
    for flag in ["group-commit-window-ms", "group-commit-max-batch"] {
        if args.opt(flag).is_some() {
            return err(format!(
                "--{flag} is not yet supported: group commit live wiring is not yet enabled on `sace-server serve` (see issue #102)"
            ));
        }
    }
    let tls = tls_from_args(&args)?;
    if args.flag("worker-mode") {
        return cmd_worker(&args, tls.as_ref()).await;
    }
    let config = serve_config(&args)?;
    std::fs::create_dir_all(&config.data_dir)?;
    // Before any repo opens: every `run_tests` projection and target dir lives under it (#282).
    if let Some(root) = args.opt("scratch-root") {
        sace_sgp::test_runner::set_scratch_root(PathBuf::from(root)).map_err(CliError)?;
    }

    // Fail closed on bad TLS material BEFORE binding the port.
    let server_tls = tls.as_ref().map(load_server_config).transpose()?;
    let auth = TokenStore::load_from_file(config.data_dir.join(TOKENS_FILE))?;
    let registry = open_serve_registry(&config)?;
    for entry in registry.list() {
        for warning in crate::adapter_pin::unpinned_warnings(&entry) {
            eprintln!("sace-server: warning: {warning}");
        }
    }
    // Fail fast (#177): an unreachable S3 endpoint or unwritable blob dir stops startup here,
    // before the port is bound, instead of failing the first upload. Never logs the secret key.
    let blob_config = config
        .blob_store
        .clone()
        .unwrap_or_else(|| crate::blob_store::BlobStoreConfig::default_local(&config.data_dir));
    let blobs = crate::blob_store::AnyBlobStore::from_config(&blob_config)
        .map_err(|e| blob_store_not_ready(&blob_config, &e))?;
    blobs
        .ensure_ready()
        .await
        .map_err(|e| blob_store_not_ready(&blob_config, &e))?;
    eprintln!(
        "sace-server: blob store {}",
        describe_blob_store(&blob_config)
    );
    let state = AppState::new(
        config.clone(),
        Arc::new(auth),
        Arc::new(registry),
        Arc::new(metrics::ServerMetrics::new()),
    )
    // Persist the session signing key across restarts. A corrupt key file fails startup.
    .with_session_key_dir(&config.data_dir)?
    .with_blob_store(Arc::new(blobs));
    let app = build_router(state.clone());

    let listener = TcpListener::bind(&config.bind_addr).await?;
    let addr = listener.local_addr()?;
    let scheme = if server_tls.is_some() {
        "https"
    } else {
        "http"
    };
    let mtls = tls.as_ref().is_some_and(|t| t.client_ca_pem.is_some());
    eprintln!(
        "sace-server: listening on {scheme}://{addr} (data-dir {}, mTLS {}, {} token(s), {} repo(s))",
        config.data_dir.display(),
        if mtls { "on" } else { "off" },
        state.auth.token_count(),
        state.registry.list().len(),
    );

    let scheduler = Arc::clone(&state.registry.config().scheduler);
    eprintln!(
        "sace-server: memory budget {} MiB for Compile / Test admission ({} compile slot(s)), \
         auto-throttled by memory pressure every {} ms",
        scheduler.static_budget_mb(),
        scheduler.compile_slots(),
        crate::pressure::SAMPLE_INTERVAL_MS,
    );

    // `<data-dir>/serve.json` lets `upgrade` (#140) find, stop and restart this server. It
    // stops it through the file `$SACE_MANAGED_STOP` names (what `sace down` writes), or
    // `<data-dir>/serve.stop` without one: no signals, so it works the same on Windows.
    let pid = std::process::id();
    let stop_file = crate::upgrade::serve_stop_file(&config.data_dir);
    record_serve_state(
        &config.data_dir,
        pid,
        &addr.to_string(),
        &stop_file,
        supervisor,
    );
    let (stop_reaper, reaper_stopped) = watch::channel(false);
    let pressure_loop = tokio::spawn(crate::pressure::run_pressure_loop(
        scheduler,
        crate::pressure::SystemPressureSampler::default(),
        reaper_stopped.clone(),
    ));
    let auto_sync = tokio::spawn(crate::auto_sync::run(state.clone(), reaper_stopped.clone()));
    let temp_root = std::env::temp_dir();
    // The repos' `gc_sweep` opt-in and test-target gate are registry instance state
    // (`open_serve_registry`); shutdown cleanup closes that same gate. `run_tests` writes under
    // the (possibly short, #282) scratch root, sace-git and older processes under the temp dir:
    // both are swept.
    let scratch = crate::scratch_maintenance::ScratchMaintenance::from_env(temp_root)
        .with_extra_root(sace_sgp::test_runner::scratch_base_dir())
        .with_test_targets(Arc::clone(&state.registry.config().test_targets));
    let (stop_scratch, scratch_stopped) = watch::channel(false);
    let scratch_clock = Arc::clone(state.registry.clock());
    let scratch_task = tokio::spawn(scratch.clone().run(scratch_stopped, scratch_clock));
    let tls_app = app.clone();
    let tls_stop = reaper_stopped.clone();
    let sharing = tokio::spawn(async move {
        if let Err(error) = crate::cli::serve_shared(tls_app, tls_stop).await {
            eprintln!("sace-server: shared TLS listener failed: {error}");
        }
    });
    let reaper = tokio::spawn(reap_leases(state, reaper_stopped));
    let shutdown = async {
        shutdown_or_stop_file(stop_file).await;
        stop_scratch.send_replace(true);
    };
    let result = match server_tls {
        Some(server_tls) => serve_https(listener, server_tls, app, shutdown).await,
        None => serve_http(listener, app, shutdown).await,
    };
    stop_scratch.send_replace(true);
    stop_reaper.send_replace(true);
    // A panicked reaper must not mask the server result; it has nothing left to flush.
    let _reaper_done = reaper.await;
    let _pressure_done = pressure_loop.await;
    let _sync_done = auto_sync.await;
    let _sharing_done = sharing.await;
    if let Err(error) = scratch_task.await {
        eprintln!("sace-server: scratch maintenance task failed: {error}");
    }
    scratch.cleanup_on_exit().await;
    crate::upgrade::clear_serve_state(&config.data_dir, pid);
    result?;
    eprintln!("sace-server: stopped cleanly");
    Ok(())
}

/// Write `<data-dir>/serve.json` for `upgrade`. A failure only disables upgrades of this
/// process, so it is reported and serving continues.
fn record_serve_state(
    data_dir: &Path,
    pid: u32,
    bind: &str,
    stop_file: &Path,
    supervisor: Option<String>,
) {
    let exe = std::env::current_exe().unwrap_or_default();
    let state = crate::upgrade::ServeState {
        pid,
        exe_sha256: crate::upgrade::file_sha256(&exe).unwrap_or_default(),
        exe,
        args: std::env::args().skip(1).collect(),
        cwd: std::env::current_dir().unwrap_or_default(),
        bind: bind.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        stop_file: Some(stop_file.to_path_buf()),
        supervisor,
        env: crate::upgrade::current_env(),
    };
    if let Err(e) = crate::upgrade::write_serve_state(data_dir, &state) {
        eprintln!(
            "sace-server: warning: cannot write serve.json ({e}); `upgrade` cannot restart this server"
        );
    }
}

/// Resolves on SIGINT / SIGTERM, a service stop, or once `stop_file` (see
/// [`crate::upgrade::serve_stop_file`]) exists.
async fn shutdown_or_stop_file(stop_file: PathBuf) {
    tokio::select! {
        () = shutdown_signal() => {}
        () = crate::upgrade::wait_for_stop_file(&stop_file) => {
            eprintln!("sace-server: {} requested a shutdown, draining connections", stop_file.display());
        }
    }
}

/// `serve --worker-mode`: a STATELESS remote compiler worker (no repos, no store, no txs) that
/// serves only `POST /v1/worker/validate` + `GET /v1/worker/health` with one warm, probed adapter
/// router, bearer-authenticated by `--worker-token` / `$SACE_WORKER_TOKEN`.
async fn cmd_worker(args: &Args, tls: Option<&TlsConfig>) -> Result<(), CliError> {
    let specs = parse_adapter_specs(&args.all("adapter"))?;
    if specs.is_empty() {
        return err("--worker-mode needs at least one --adapter <spec>");
    }
    let token = worker_token_arg(args)?;
    let generation: u64 = args.parsed("worker-generation", 1)?;
    let server_tls = tls.map(load_server_config).transpose()?;
    let root = args.opt("root").map(PathBuf::from);
    let adapter = crate::remote_worker::spawn_worker_adapter(&specs, root.as_deref())?;
    let app = crate::remote_worker::routes(crate::remote_worker::WorkerState::new(
        adapter, &token, generation,
    ));
    let listener = TcpListener::bind(args.opt("bind").unwrap_or("127.0.0.1:8444")).await?;
    let addr = listener.local_addr()?;
    let scheme = if server_tls.is_some() {
        "https"
    } else {
        "http"
    };
    eprintln!("sace-server: remote compiler worker on {scheme}://{addr} (generation {generation})");
    match server_tls {
        Some(server_tls) => serve_https(listener, server_tls, app, shutdown_signal()).await?,
        None => serve_http(listener, app, shutdown_signal()).await?,
    }
    eprintln!("sace-server: worker stopped cleanly");
    Ok(())
}

/// Background maintenance until `stop` flips to `true`: reap expired leases every
/// [`REAP_INTERVAL`] and live-reload admin files every [`RELOAD_INTERVAL`].
async fn reap_leases(state: AppState, mut stop: watch::Receiver<bool>) {
    let mut reap = tokio::time::interval(REAP_INTERVAL);
    reap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reload = tokio::time::interval(RELOAD_INTERVAL);
    reload.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _tick = reap.tick() => reap_open_repos(&state).await,
            _tick = reload.tick() => reload_admin_files(&state).await,
            _changed = stop.changed() => break,
        }
    }
}

/// One live-reload check of `tokens.json` + `registry.json` (file I/O on the blocking pool).
async fn reload_admin_files(state: &AppState) {
    let state = state.clone();
    match tokio::task::spawn_blocking(move || state.reload_changed_admin_files()).await {
        Ok(Ok(())) => {}
        // Logged once per bad file version (fingerprints are remembered); live state is kept.
        Ok(Err(e)) => eprintln!("sace-server: live reload rejected, keeping current state: {e}"),
        Err(e) => eprintln!("sace-server: live reload task failed: {e}"),
    }
}

/// Load the persisted multi-repo registry (`{data_dir}/registry.json`), creating `data_dir`.
fn open_registry(data_dir: &Path) -> Result<RepoRegistry, CliError> {
    RepoRegistry::open_at(data_dir).map_err(CliError::from)
}

mod commands;

#[cfg(test)]
use commands::{GIT_PULL_OPTS, GIT_STATUS_OPTS, git_pull_args, git_status_args};
use commands::{
    cmd_apply_delta, cmd_doctor, cmd_git, cmd_repo, cmd_repo_config, cmd_token, cmd_upgrade,
};

/// Dispatch one CLI invocation; `Ok` carries the exit code (non-zero only for a `git pull` that
/// did not merge, see [`GIT_PULL_CONFLICT_EXIT`]).
async fn run(raw: &[String]) -> Result<ExitCode, CliError> {
    let Some((cmd, rest)) = raw.split_first() else {
        println!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    match cmd.as_str() {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "serve" => cmd_serve(rest).await,
        "token" => cmd_token(rest),
        "repo" if rest.first().map(String::as_str) == Some("config") => {
            return cmd_repo_config(&rest[1..]);
        }
        "repo" => cmd_repo(rest),
        "apply-delta" => cmd_apply_delta(rest).await,
        "git" => return cmd_git(rest).await,
        "doctor" => return cmd_doctor(rest).await,
        "upgrade" => return cmd_upgrade(rest).await,
        other => err(format!(
            "unknown command `{other}` (run `sace-server --help`)"
        )),
    }
    .map(|()| ExitCode::SUCCESS)
}

/// One maintenance pass ([`crate::maintenance_tick`]): lease reaping (durable rows AND
/// SGP engine txs) over every open repo handle, plus queue / tx gauges.
async fn reap_open_repos(state: &AppState) {
    let _report = crate::maintenance_tick(state).await;
}

/// The registry `serve` hosts: `--lease-ms` / `--workers` / `--test-slots` / queue depth flow
/// into every repo.
fn open_serve_registry(config: &ServerConfig) -> Result<RepoRegistry, CliError> {
    let mut registry_config = RegistryConfig::new(&config.data_dir);
    registry_config.default_lease_ms = config.default_lease_ms;
    registry_config.compiler.max_workers = config.compiler_workers_per_repo;
    registry_config.adapter_idle_secs = config.adapter_idle_secs;
    registry_config.compiler.max_queue_depth = config.max_compile_queue;
    registry_config.two_phase_max_symbols = config.two_phase_max_symbols;
    registry_config.tx_warn_threshold = config.tx_warn_threshold;
    registry_config.test_slots_per_repo = config.test_slots_per_repo;
    // ONE lane scheduler (issue #101) shared by every repo: `--memory-budget-mb` or the
    // auto-detected budget, one exclusive `Compile` slot per compiler worker.
    let budget_mb = config
        .memory_budget_mb
        .unwrap_or_else(crate::pressure::detect_static_budget_mb);
    registry_config.scheduler = Arc::new(crate::scheduler::LaneScheduler::new(
        budget_mb,
        config.compiler_workers_per_repo,
    ));
    registry_config.group_commit_window_ms = config.group_commit_window_ms;
    registry_config.group_commit_max_batch = config.group_commit_max_batch;
    registry_config
        .remote_workers
        .clone_from(&config.remote_workers);
    // Repos registered or extended over REST pin their stdio adapters too (#139).
    registry_config.pin_adapters = true;
    // `serve` opts its repos' `gc_sweep` in to reaping dead processes' scratch dirs (#231).
    registry_config.scratch_gc = Some(sace_sgp::scratch_gc::default_scratch_gc_config());
    Ok(RepoRegistry::open(
        registry_config,
        Arc::new(sace_sgp::SystemClock),
    )?)
}

async fn managed_shutdown() {
    if let Some(path) = std::env::var_os("SACE_MANAGED_STOP") {
        let stop = PathBuf::from(path);
        while !stop.is_file() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests;
