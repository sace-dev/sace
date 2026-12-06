use super::client::{self, LocalDaemonClient};
use crate::auth::{Role, TokenStore};
use serde_json::Value;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

pub(super) fn lock(home: &Path) -> super::Result<File> {
    fs::create_dir_all(home)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.join("control.lock"))?;
    file.lock()?;
    Ok(file)
}

/// The local daemon's repository listing and runtime diagnostics, or why it is not reachable.
pub(super) async fn status(home: &Path) -> super::Result<Value> {
    let client = LocalDaemonClient::local(home)?;
    let mut reply = client.probe().await?;
    if let Ok(Ok(diagnostics)) =
        tokio::time::timeout(Duration::from_secs(5), client.get("/v1/health/diagnostics")).await
        && let Some(obj) = reply.as_object_mut()
    {
        obj.insert("diagnostics".into(), diagnostics);
    }
    Ok(reply)
}

pub(super) async fn down(home: &Path) -> super::Result<()> {
    let _lock = lock(home)?;
    status(home).await?;
    super::write_private(&home.join("stop"), b"stop")?;
    tokio::time::timeout(Duration::from_secs(35), async {
        while status(home).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?;
    Ok(())
}

pub(super) fn mint(home: &Path, agent: &str, role: Role, repo: &str) -> super::Result<String> {
    let data = home.join("data");
    fs::create_dir_all(&data)?;
    let path = data.join("tokens.json");
    let store = TokenStore::load_from_file(&path)?;
    let token = store.mint_token(agent, role, vec![repo.into()])?.token;
    store.save_to_file(&path)?;
    Ok(token)
}

/// How long one liveness probe of the local daemon may take.
const LIVE_PROBE: Duration = Duration::from_secs(1);

/// How long a freshly spawned daemon has to answer its first request.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

/// A launched daemon process whose startup [`start_at`] watches.
trait DaemonProcess {
    /// Whether the process has already exited (it failed to start).
    fn exited(&mut self) -> std::io::Result<bool>;
    /// Stop a daemon that never became ready.
    fn stop(&mut self);
}

impl DaemonProcess for std::process::Child {
    fn exited(&mut self) -> std::io::Result<bool> {
        Ok(self.try_wait()?.is_some())
    }

    fn stop(&mut self) {
        sace_host::kill_tree(self);
        let _ = self.wait();
    }
}

/// The local daemon at [`client::bind`], started if it is down. Safe to call concurrently.
///
/// A live daemon is returned without locking. Otherwise this takes `control.lock` and probes
/// again before spawning, so concurrent local callers
/// start at most one daemon. A caller that already holds [`lock`] uses [`start`].
pub(crate) async fn ensure_local_started(home: &Path) -> super::Result<LocalDaemonClient> {
    ensure_local_started_at(home, client::bind()?).await
}

/// [`ensure_local_started`] for a daemon bound to loopback `addr`.
pub(super) async fn ensure_local_started_at(
    home: &Path,
    addr: SocketAddr,
) -> super::Result<LocalDaemonClient> {
    ensure_started_at(home, addr, spawn_server).await
}

async fn ensure_started_at<P, L>(
    home: &Path,
    addr: SocketAddr,
    launch: L,
) -> super::Result<LocalDaemonClient>
where
    P: DaemonProcess,
    L: FnOnce(&Path, SocketAddr) -> super::Result<P>,
{
    if let Ok(token) = client::read_admin_token(home) {
        let api = LocalDaemonClient::at(addr, &token, None)?;
        if api.is_live(LIVE_PROBE).await {
            return Ok(api);
        }
    }
    let owned = home.to_path_buf();
    let _lock = tokio::task::spawn_blocking(move || lock(&owned)).await??;
    start_at(home, addr, launch).await
}

/// The local daemon, started (with a freshly minted admin token on first use) if it is down.
/// The caller holds [`lock`]; everyone else uses [`ensure_local_started`].
pub(super) async fn start(home: &Path) -> super::Result<LocalDaemonClient> {
    start_at(home, client::bind()?, spawn_server).await
}

async fn start_at<P, L>(
    home: &Path,
    addr: SocketAddr,
    launch: L,
) -> super::Result<LocalDaemonClient>
where
    P: DaemonProcess,
    L: FnOnce(&Path, SocketAddr) -> super::Result<P>,
{
    let admin_file = client::admin_token_path(home);
    let token = match fs::read_to_string(&admin_file) {
        Ok(token) => token,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let token = mint(home, "sace-local", Role::Admin, "*")?;
            super::write_private(&admin_file, token.as_bytes())?;
            token
        }
        Err(error) => return Err(error.into()),
    };
    let api = LocalDaemonClient::at(addr, &token, None)?;
    if api.is_live(LIVE_PROBE).await {
        return Ok(api);
    }
    let stop = home.join("stop");
    match fs::remove_file(&stop) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Use stderr so command output on stdout stays machine-readable.
    eprintln!(
        "sace: starting the local SACE daemon at {addr} (log: {})",
        home.join("daemon.log").display()
    );
    let mut child = launch(home, addr)?;
    let ready = tokio::time::timeout(STARTUP_TIMEOUT, async {
        loop {
            if child.exited()? {
                return Err("the SACE daemon exited during startup".into());
            }
            if api.is_live(LIVE_PROBE).await {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    match ready {
        Ok(Ok(())) => Ok(api),
        Ok(Err(error)) => {
            child.stop();
            Err(error)
        }
        Err(_) => {
            child.stop();
            Err("the SACE daemon did not become ready. Check ~/.sace/daemon.log".into())
        }
    }
}

/// Spawn `serve` on loopback `addr` with `home`'s data directory, detached from our stdio.
fn spawn_server(home: &Path, addr: SocketAddr) -> super::Result<std::process::Child> {
    let log = File::options()
        .create(true)
        .append(true)
        .open(home.join("daemon.log"))?;
    let (program, leading) = resolve_server_exe()?;
    let mut command = sace_host::command(program);
    command
        .args(leading)
        .args([
            "serve",
            "--insecure-http",
            "--bind",
            &addr.to_string(),
            "--data-dir",
        ])
        .arg(home.join("data"))
        .env("SACE_MANAGED_STOP", home.join("stop"))
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0000_0008);
    }
    Ok(sace_host::spawn_in_group(&mut command)?)
}

/// The `sace-server` executable's name, run as `sace-server serve ...`.
const SERVER_BIN: &str = "sace-server";

/// The `sace` executable's name, run as `sace server serve ...`.
const SACE_BIN: &str = "sace";

/// Arguments before `serve` for each executable.
const SERVER_ARGS: &[&str] = &[];

const SACE_ARGS: &[&str] = &["server"];

/// An executable that runs the server, plus the arguments that precede `serve`.
type ServerExe = (PathBuf, &'static [&'static str]);

/// The program that runs `serve`: this executable when it is `sace-server` or `sace`, else a
/// sibling `sace-server` / `sace`, else either on `PATH`. A front end such as `sgp` therefore
/// never spawns itself as `sgp server serve`.
pub(crate) fn resolve_server_exe() -> super::Result<ServerExe> {
    let current = std::env::current_exe().ok();
    server_exe_from(current.as_deref(), Path::is_file)
        .or_else(|| sace_host::resolve_program(SERVER_BIN, None).map(|path| (path, SERVER_ARGS)))
        .or_else(|| sace_host::resolve_program(SACE_BIN, None).map(|path| (path, SACE_ARGS)))
        .ok_or_else(|| {
            "cannot find the `sace-server` or `sace` executable next to this program or on PATH; \
             reinstall SACE"
                .into()
        })
}

/// [`resolve_server_exe`] without `PATH`: `current` itself, else its siblings that `exists`.
fn server_exe_from(current: Option<&Path>, exists: impl Fn(&Path) -> bool) -> Option<ServerExe> {
    let current = current?;
    match current.file_stem().and_then(OsStr::to_str) {
        Some(SERVER_BIN) => return Some((current.to_path_buf(), SERVER_ARGS)),
        Some(SACE_BIN) => return Some((current.to_path_buf(), SACE_ARGS)),
        _ => {}
    }
    let dir = current.parent()?;
    [(SERVER_BIN, SERVER_ARGS), (SACE_BIN, SACE_ARGS)]
        .into_iter()
        .map(|(name, args)| {
            let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
            (dir.join(file), args)
        })
        .find(|(path, _)| exists(path))
}

#[cfg(test)]
/// Whether `url` addresses the managed local daemon listening on `bind`: plain `http`, the
/// bind IP or `localhost`, and exactly the bind port. Only such a URL (or none at all) may
/// auto-start a daemon; a remote or HTTPS server, or any other port, never does.
pub(crate) fn is_local_managed_bind(url: &str, bind: SocketAddr) -> bool {
    use std::net::IpAddr;
    let Ok(uri) = url.parse::<http::Uri>() else {
        return false;
    };
    let Some(host) = uri.host() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let same_host = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip == bind.ip());
    uri.scheme_str() == Some("http") && same_host && uri.port_u16().unwrap_or(80) == bind.port()
}

#[cfg(test)]
mod tests {
    use super::{
        DaemonProcess, SACE_ARGS, SERVER_ARGS, ensure_started_at, is_local_managed_bind,
        server_exe_from,
    };
    use axum::Json;
    use axum::Router;
    use axum::routing::get;
    use serde_json::json;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    fn exe(name: &str) -> String {
        format!("{name}{}", std::env::consts::EXE_SUFFIX)
    }

    #[test]
    fn server_exe_prefers_itself_then_sibling_server_then_sibling_sace() {
        let dir = Path::new("/opt/sace/bin");
        let sgp = dir.join(exe("sgp"));
        let server = dir.join(exe("sace-server"));
        let sace = dir.join(exe("sace"));

        let both = |path: &Path| path == server || path == sace;
        assert_eq!(
            server_exe_from(Some(&sgp), both),
            Some((server.clone(), SERVER_ARGS))
        );
        let only_sace = |path: &Path| path == sace;
        assert_eq!(
            server_exe_from(Some(&sgp), only_sace),
            Some((sace.clone(), SACE_ARGS))
        );
        assert_eq!(server_exe_from(Some(&sgp), |_| false), None);
        assert_eq!(server_exe_from(None, |_| true), None);

        // `sace` and `sace-server` run themselves, never a sibling of another version.
        assert_eq!(
            server_exe_from(Some(&sace), both),
            Some((sace.clone(), SACE_ARGS))
        );
        assert_eq!(
            server_exe_from(Some(&server), |_| false),
            Some((server.clone(), SERVER_ARGS))
        );
        // Whatever the front end is called, it is never spawned to run `serve`.
        for front_end in ["sgp", "sace-hook-guard", "claude"] {
            let current = dir.join(exe(front_end));
            let picked = server_exe_from(Some(&current), both);
            assert!(
                picked.is_some_and(|(path, _)| path != current),
                "{front_end}"
            );
        }
    }

    #[test]
    fn only_the_managed_loopback_bind_is_local() -> TestResult {
        let bind: SocketAddr = "127.0.0.1:8442".parse()?;
        for url in [
            "http://127.0.0.1:8442",
            "http://127.0.0.1:8442/",
            "http://localhost:8442",
            "http://LOCALHOST:8442/v1/repos/demo/sgp?repo=demo",
        ] {
            assert!(is_local_managed_bind(url, bind), "{url}");
        }
        for url in [
            "https://127.0.0.1:8442",
            "http://127.0.0.1:9000",
            "http://127.0.0.1",
            "http://127.0.0.2:8442",
            "http://10.0.0.5:8442",
            "http://sace.example:8442",
            "https://sace.example",
            "https://sace.example:8442/v1/repos/demo/sgp",
            "http://[::1]:8442",
            "not a url",
            "",
        ] {
            assert!(!is_local_managed_bind(url, bind), "{url}");
        }
        let v6: SocketAddr = "[::1]:9443".parse()?;
        assert!(is_local_managed_bind("http://[::1]:9443/", v6));
        assert!(is_local_managed_bind("http://localhost:9443", v6));
        assert!(!is_local_managed_bind("http://127.0.0.1:9443", v6));
        Ok(())
    }

    /// A stand-in daemon that never exits on its own.
    struct Stub;

    impl DaemonProcess for Stub {
        fn exited(&mut self) -> std::io::Result<bool> {
            Ok(false)
        }

        fn stop(&mut self) {}
    }

    /// A daemon process that died before answering.
    struct Dead;

    impl DaemonProcess for Dead {
        fn exited(&mut self) -> std::io::Result<bool> {
            Ok(true)
        }

        fn stop(&mut self) {}
    }

    /// Serve a stub daemon's `GET /v1/repos` on `addr` from the current runtime.
    fn serve_stub(addr: SocketAddr) -> std::io::Result<()> {
        let listener = std::net::TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let app = Router::new().route("/v1/repos", get(|| async { Json(json!({ "repos": [] })) }));
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(())
    }

    fn scratch_home(tag: &str) -> std::io::Result<PathBuf> {
        let home =
            std::env::temp_dir().join(format!("sace-daemon-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home)?;
        Ok(home)
    }

    fn free_addr() -> std::io::Result<SocketAddr> {
        std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_callers_launch_exactly_one_daemon() -> TestResult {
        let home = scratch_home("concurrent")?;
        let addr = free_addr()?;
        let launches = Arc::new(AtomicUsize::new(0));
        let mut callers = Vec::new();
        for _ in 0..8 {
            let home = home.clone();
            let launches = Arc::clone(&launches);
            callers.push(tokio::spawn(async move {
                ensure_started_at(&home, addr, move |_: &Path, addr| {
                    launches.fetch_add(1, Ordering::SeqCst);
                    serve_stub(addr)?;
                    Ok(Stub)
                })
                .await
                .map(|_| ())
            }));
        }
        for caller in callers {
            caller.await??;
        }
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        // The admin token was minted once and every later call finds the live daemon.
        let token = std::fs::read_to_string(home.join("local-admin.token"))?;
        assert!(!token.trim().is_empty());
        ensure_started_at(&home, addr, |_: &Path, _| -> super::super::Result<Stub> {
            Err("a live daemon must not be relaunched".into())
        })
        .await?;
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&home);
        Ok(())
    }

    #[tokio::test]
    async fn a_daemon_that_exits_during_startup_is_reported() -> TestResult {
        let home = scratch_home("dead")?;
        let addr = free_addr()?;
        let error = ensure_started_at(&home, addr, |_: &Path, _| Ok(Dead))
            .await
            .err()
            .ok_or("expected a startup failure")?;
        assert_eq!(error.to_string(), "the SACE daemon exited during startup");
        let _ = std::fs::remove_dir_all(&home);
        Ok(())
    }
}
