//! #160 end to end against the real `sace-server serve` binary: `POST /v1/repos/new` creates
//! zero-Git projects that `/v1/status` and SGP see at once, and `POST /v1/repos/{repo}/deps` /
//! the `install_packages` SGP tool commit manifest + lockfile changes made by an offline fake
//! package manager (`SACE_DEPS_COMMAND_OVERRIDE`) onto the repo's SACE `main`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helper"
)]

use sace_server::auth;
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::Duration;

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace-new-deps-e2e-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// One buffered HTTP/1.1 response.
struct Reply {
    status: u16,
    #[allow(dead_code, reason = "integration test helper")]
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    #[allow(dead_code, reason = "integration test helper")]
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Decode a `Transfer-Encoding: chunked` body.
fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let Some(end) = raw.windows(2).position(|w| w == b"\r\n") else {
            return out;
        };
        let size_text = String::from_utf8_lossy(&raw[..end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap().trim(), 16).unwrap();
        if size == 0 {
            return out;
        }
        let start = end + 2;
        out.extend_from_slice(&raw[start..start + size]);
        raw = &raw[start + size + 2..];
    }
}

/// A running `sace-server serve --insecure-http` child (killed on drop) and its tokens.
struct Server {
    addr: String,
    data: PathBuf,
    child: Child,
    admin: String,
    committer: String,
    reader: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn boot(dir: &Path, env: &[(&str, String)]) -> Self {
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let tokens = data.join("tokens.json");
        let store = auth::TokenStore::load_from_file(&tokens).unwrap();
        let mint = |agent: &str, role| {
            store
                .mint_token(agent, role, vec![auth::ALL_REPOS.to_string()])
                .unwrap()
                .token
        };
        let admin = mint("e2e-admin", auth::Role::Admin);
        let committer = mint("e2e-agent", auth::Role::Commit);
        let reader = mint("e2e-reader", auth::Role::Read);
        store.save_to_file(&tokens).unwrap();
        let addr = format!("127.0.0.1:{}", free_port());
        let child = sace_host::command(env!("CARGO_BIN_EXE_sace-server"))
            .args([
                "serve",
                "--bind",
                &addr,
                "--insecure-http",
                "--workers",
                "1",
                // Raw canonical tools: opt out of the enforced default `sgp` profile.
                "--tool-profile",
                "core",
            ])
            .arg("--data-dir")
            .arg(&data)
            .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let server = Self {
            addr,
            data,
            child,
            admin,
            committer,
            reader,
        };
        for _ in 0..240 {
            if server
                .try_request("GET", "/healthz", None, &[], None)
                .is_some_and(|reply| reply.status == 200)
            {
                return server;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        panic!("sace-server never answered /healthz on {}", server.addr);
    }

    fn try_request(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Option<Reply> {
        let mut stream = TcpStream::connect(&self.addr).ok()?;
        stream.set_read_timeout(Some(Duration::from_mins(2))).ok()?;
        let payload = body.map(Value::to_string).unwrap_or_default();
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Length: {}\r\n",
            self.addr,
            payload.len()
        );
        if body.is_some() {
            head.push_str("Content-Type: application/json\r\n");
        }
        if let Some(token) = token {
            write!(head, "Authorization: Bearer {token}\r\n").unwrap();
        }
        for (name, value) in headers {
            write!(head, "{name}: {value}\r\n").unwrap();
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).ok()?;
        stream.write_all(payload.as_bytes()).ok()?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).ok()?;
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&raw[..split]).into_owned();
        let mut lines = head.split("\r\n");
        let status = lines.next()?.split(' ').nth(1)?.parse().ok()?;
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect();
        let mut body = raw[split + 4..].to_vec();
        let chunked = headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("transfer-encoding") && v.eq_ignore_ascii_case("chunked")
        });
        if chunked {
            body = dechunk(&body);
        }
        Some(Reply {
            status,
            headers,
            body,
        })
    }

    fn request(&self, method: &str, path: &str, token: &str, body: Option<&Value>) -> Reply {
        self.try_request(method, path, Some(token), &[], body)
            .unwrap_or_else(|| panic!("{method} {path}: no reply"))
    }

    fn new_project(&self, token: &str, body: &Value) -> Reply {
        self.request("POST", "/v1/repos/new", token, Some(body))
    }

    fn deps(&self, repo: &str, token: &str, body: &Value) -> Reply {
        self.request("POST", &format!("/v1/repos/{repo}/deps"), token, Some(body))
    }

    /// Direct `POST /v1/repos/{repo}/sgp` pipeline request.
    fn sgp_call(&self, repo: &str, token: &str, pipeline: &Value) -> (u16, Value) {
        let path = format!("/v1/repos/{repo}/sgp");
        let reply = self
            .try_request("POST", &path, Some(token), &[], Some(pipeline))
            .unwrap();
        (reply.status, reply.json())
    }
}

#[test]
fn new_projects_are_zero_git_listed_and_served_over_sgp_at_once() {
    let dir = scratch_dir("new");
    let server = Server::boot(&dir, &[]);
    let projects = server.data.join("projects");

    let denied = server.new_project(&server.reader, &json!({ "name": "nope" }));
    assert_eq!(denied.status, 403, "{}", denied.text());
    let denied = server.new_project(&server.committer, &json!({ "name": "nope" }));
    assert_eq!(denied.status, 403, "{}", denied.text());
    for bad in [
        json!({ "name": "../escape" }),
        json!({ "name": ".hidden" }),
        json!({ "name": "new" }),
        json!({ "name": "ok", "template": "cobol" }),
        json!({ "name": "ok", "shell": "sh -c id" }),
        json!({ "name": "ok", "description": "two\nlines" }),
    ] {
        let reply = server.new_project(&server.admin, &bad);
        assert_eq!(reply.status, 400, "{bad}: {}", reply.text());
        assert_eq!(reply.json()["ok"], false);
    }
    assert!(!dir.join("escape").exists() && !server.data.join("escape").exists());
    assert!(!projects.join("ok").exists() && !projects.join("nope").exists());

    for (template, marker) in [
        ("empty", "README.md"),
        ("rust", "Cargo.toml"),
        ("typescript", "package.json"),
        ("python", "pyproject.toml"),
    ] {
        let name = format!("demo-{template}");
        let reply = server.new_project(
            &server.admin,
            &json!({ "name": name, "template": template, "description": "E2E demo" }),
        );
        assert_eq!(reply.status, 201, "{template}: {}", reply.text());
        let repo = &reply.json()["repo"];
        assert_eq!(repo["repo_id"], name.as_str());
        assert_eq!(repo["template"], template);
        assert_eq!(repo["git"], false);
        assert!(repo["commit_id"].as_str().is_some_and(|id| !id.is_empty()));
        let root = PathBuf::from(repo["repo_root"].as_str().unwrap());
        assert_eq!(
            root,
            sace_host::canonical_plain(&projects.join(&name)).unwrap()
        );
        assert!(root.join(marker).is_file(), "{template}: {marker}");
        assert!(!root.join(".git").exists(), "{template}: zero Git");

        let (status, body) = server.sgp_call(
            &name,
            &server.reader,
            &json!({ "steps": [{ "op": "list" }] }),
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["ok"], true, "{body}");
        let listed = body["result"]["steps"][0]["result"].to_string();
        assert!(listed.contains(marker), "{template}: {listed}");
    }
    let status = server.request("GET", "/v1/status", &server.admin, None);
    assert_eq!(status.status, 200, "{}", status.text());
    let status = status.text();
    for template in ["empty", "rust", "typescript", "python"] {
        assert!(status.contains(&format!("\"demo-{template}\"")), "{status}");
    }
    let listed = server
        .request("GET", "/v1/repos", &server.reader, None)
        .json();
    assert_eq!(listed["count"], 4, "{listed}");

    for duplicate in ["demo-rust", "DEMO-RUST"] {
        let reply = server.new_project(
            &server.admin,
            &json!({ "name": duplicate, "template": "empty" }),
        );
        assert_eq!(reply.status, 409, "{duplicate}: {}", reply.text());
    }
    // A leftover directory that is not a registered repo also conflicts, and is kept.
    std::fs::create_dir_all(projects.join("stray")).unwrap();
    let reply = server.new_project(&server.admin, &json!({ "name": "stray" }));
    assert_eq!(reply.status, 409, "{}", reply.text());
    assert!(projects.join("stray").is_dir());
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `true` when `pattern` occurs in `path` at `main` of `repo`.
fn on_main(server: &Server, repo: &str, pattern: &str, path: &str) -> bool {
    let reply = server.request(
        "GET",
        &format!("/v1/repos/{repo}/grep?pattern={pattern}&limit=50"),
        &server.reader,
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.text().contains(path)
}

fn head_of(server: &Server, repo: &str) -> String {
    let reply = server.request(
        "GET",
        &format!("/v1/repos/{repo}/head"),
        &server.reader,
        None,
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.text()
}

#[test]
fn deps_route_and_install_packages_commit_manifest_and_lockfile_offline() {
    let dir = scratch_dir("deps");
    let log = dir.join("calls.log");
    let exe = std::env::current_exe().unwrap();
    // The override is whitespace-split. Resolve the binary via PATH so paths with
    // spaces in the checkout or target directory still work.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(exe.parent().unwrap().to_path_buf()).chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let server = Server::boot(
        &dir,
        &[
            (
                "SACE_DEPS_COMMAND_OVERRIDE",
                format!(
                    "{} --exact fake_package_manager_probe --",
                    exe.file_name().unwrap().to_str().unwrap()
                ),
            ),
            ("PATH", path.into_string().unwrap()),
            ("DEPS_E2E_CALL_LOG", log.to_str().unwrap().to_string()),
            (
                "SACE_DEPS_WORK_DIR",
                dir.join("deps-work").to_string_lossy().into_owned(),
            ),
        ],
    );
    let repo = "deps-demo";
    let created = server.new_project(
        &server.admin,
        &json!({ "name": repo, "template": "typescript" }),
    );
    assert_eq!(created.status, 201, "{}", created.text());

    let add = json!({ "action": "add", "packages": ["left-pad@^1.3.0"], "manager": "pnpm" });
    let denied = server.deps(repo, &server.reader, &add);
    assert_eq!(denied.status, 403, "{}", denied.text());
    for hostile in [json!(["--evil-flag"]), json!(["; rm -rf /"])] {
        let body = json!({ "action": "add", "packages": hostile, "manager": "pnpm" });
        let reply = server.deps(repo, &server.committer, &body);
        assert_eq!(reply.status, 400, "{hostile}: {}", reply.text());
    }
    assert!(
        !log.exists(),
        "no package manager ran for rejected requests"
    );

    let reply = server.deps(repo, &server.committer, &add);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let added = &reply.json()["result"];
    assert_eq!(added["manager"], "pnpm");
    let commit = added["commit_id"].as_str().unwrap().to_string();
    assert_eq!(
        added["updated_files"],
        json!(["package.json", "pnpm-lock.yaml"]),
        "{added}"
    );
    assert!(head_of(&server, repo).contains(&commit));
    assert!(on_main(&server, repo, "left-pad", "package.json"));
    assert!(on_main(&server, repo, "left-pad", "pnpm-lock.yaml"));

    let remove = json!({ "action": "remove", "packages": ["left-pad"], "manager": "pnpm" });
    let reply = server.deps(repo, &server.admin, &remove);
    assert_eq!(reply.status, 200, "{}", reply.text());
    let removed_body = reply.json();
    let removed = removed_body.get("result").unwrap_or(&removed_body);
    let commit = removed["commit_id"].as_str().unwrap().to_string();
    assert_eq!(
        removed["updated_files"],
        json!(["package.json", "pnpm-lock.yaml"]),
        "{removed}"
    );
    assert!(head_of(&server, repo).contains(&commit));
    assert!(!on_main(&server, repo, "left-pad", "package.json"));
    assert!(!on_main(&server, repo, "left-pad", "pnpm-lock.yaml"));

    let reply = server.deps(
        repo,
        &server.committer,
        &json!({ "action": "sync", "manager": "pnpm" }),
    );
    assert_eq!(reply.status, 200, "{}", reply.text());
    let synced = &reply.json()["result"];
    assert_eq!(
        synced["updated_files"],
        json!(["pnpm-lock.yaml"]),
        "{synced}"
    );
    let commit = synced["commit_id"].as_str().unwrap().to_string();
    assert!(head_of(&server, repo).contains(&commit));
    assert!(on_main(&server, repo, "synced", "pnpm-lock.yaml"));

    let calls = std::fs::read_to_string(&log).unwrap();
    let calls: Vec<&str> = calls.lines().collect();
    assert_eq!(
        calls,
        [
            "pnpm add --ignore-scripts left-pad@^1.3.0",
            "pnpm remove left-pad",
            "pnpm install --ignore-scripts",
        ]
    );
    let root = server.data.join("projects").join(repo);
    assert!(!root.join(".git").exists());
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Offline package manager subprocess for the dependency routes test.
#[test]
fn fake_package_manager_probe() {
    let Some(log) = std::env::var_os("DEPS_E2E_CALL_LOG") else {
        return;
    };
    let args: Vec<_> = std::env::args()
        .skip_while(|arg| arg != "--")
        .skip(1)
        .collect();
    let [manager, action, options @ ..] = args.as_slice() else {
        panic!("missing package manager or action: {args:?}");
    };
    assert_eq!(manager, "pnpm");
    let mut log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    writeln!(log_file, "{}", args.join(" ")).unwrap();

    let manifest_path = "package.json";
    let lock_path = "pnpm-lock.yaml";
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(manifest_path).unwrap()).unwrap();
    match action.as_str() {
        "add" => {
            let spec = options.iter().find(|arg| !arg.starts_with('-')).unwrap();
            let (name, version) = spec.rsplit_once('@').unwrap();
            manifest["dependencies"] = json!({ (name): version });
            std::fs::write(
                lock_path,
                format!(
                    "lockfileVersion: '9.0'\n\nimporters:\n  .:\n    dependencies:\n      {name}:\n        specifier: '{version}'\n"
                ),
            )
            .unwrap();
        }
        "remove" => {
            manifest.as_object_mut().unwrap().remove("dependencies");
            std::fs::write(lock_path, "lockfileVersion: '9.0'\n\nimporters:\n  .: {}\n").unwrap();
        }
        "install" => {
            let mut lock = std::fs::OpenOptions::new()
                .append(true)
                .open(lock_path)
                .unwrap();
            writeln!(lock, "# synced").unwrap();
            return;
        }
        _ => panic!("unexpected package manager action: {action}"),
    }
    std::fs::write(
        manifest_path,
        format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap()),
    )
    .unwrap();
}
