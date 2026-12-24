//! A server whose repositories have one file, `app.sal`, that shows its functions further to the
//! right than they are stored.

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt as _;
use sace_adapter_text::TextAdapter;
use sace_engine::{LanguageAdapter, SoundnessMode};
use sace_model::{ContainerId, ProjectedContainer, Snapshot, SymbolMapEntry};
use sace_server::auth::{ALL_REPOS, Role, TokenStore};
use sace_server::metrics::ServerMetrics;
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_server::{AppState, ServerConfig, build_router};
use sace_sgp::SystemClock;
use sace_sgp::adapter_catalog::{BuiltinAdapterSpec, Detection, Wiring, register_extra_builtin};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use tower::ServiceExt as _;

/// A stand-in for the SAL adapter: one symbol for each function of `app.sal`, stored without the
/// indentation of its namespace. Such a file starts with `namespace app`, ends with `end`, and
/// has one blank line between its functions.
struct Namespaced(TextAdapter);

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for Namespaced => |this| this.0;

    fn language(&self) -> &str {
        "sal"
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        (path == "app.sal").then(|| "sal".to_owned())
    }

    fn import_with_source_aliases(
        &self,
        repo_root: &str,
        _rel_paths: Option<&[String]>,
        _aliases: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Snapshot, String> {
        let app = std::fs::read_to_string(std::path::Path::new(repo_root).join("app.sal"))
            .map_err(|error| error.to_string())?;
        let mut snapshot = self
            .0
            .parse_in_memory("app.txt", &app)
            .map_err(|error| format!("{error:?}"))?;
        let (_, whole) = snapshot.symbols.pop_first().ok_or("no symbol")?;
        let container = snapshot.containers.values_mut().next().ok_or("no file")?;
        "sal".clone_into(&mut container.language);
        "app.sal".clone_into(&mut container.path_meta);
        container.members.clear();
        for (rank, (name, body)) in (0..).zip(stored_functions(&app)) {
            let mut symbol = whole.clone();
            symbol.symbol_id = format!("sym_{name}");
            symbol.display_name = name;
            "sal".clone_into(&mut symbol.language);
            symbol.order_rank = rank;
            symbol.body = body;
            symbol.rehash();
            container.members.push(symbol.symbol_id.clone());
            snapshot.symbols.insert(symbol.symbol_id.clone(), symbol);
        }
        Ok(snapshot)
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let container = snapshot.containers.get(container_id).ok_or("no file")?;
        let mut text = "namespace app\n".to_owned();
        let mut map = Vec::new();
        for (index, id) in container.members.iter().enumerate() {
            if index > 0 {
                text.push('\n');
            }
            let start = text.len() + 2;
            for line in snapshot.symbols.get(id).ok_or("no symbol")?.body.lines() {
                let indent = if line.is_empty() { "" } else { "  " };
                text.extend([indent, line, "\n"]);
            }
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len() - 1,
                symbol_id: Some(id.clone()),
                line_offset: 1,
            });
        }
        text.push_str("end\n");
        Ok(ProjectedContainer {
            files: BTreeMap::from([(container.path_meta.clone(), text)]),
            maps: BTreeMap::from([(container.path_meta.clone(), map)]),
        })
    }
}

/// The functions of `app` by name, as they are stored.
pub(super) fn stored_functions(app: &str) -> Vec<(String, String)> {
    let mut functions: Vec<(String, String)> = Vec::new();
    for line in app.lines().skip(1).filter(|line| *line != "end") {
        let line = line.strip_prefix("  ").unwrap_or(line);
        if let Some(name) = line.strip_prefix("function ") {
            let name = name.split('(').next().unwrap_or_default().to_owned();
            functions.push((name, line.to_owned()));
        } else if let Some((_, body)) = functions.last_mut() {
            body.push('\n');
            body.push_str(line);
        }
    }
    for (_, body) in &mut functions {
        body.truncate(body.trim_end_matches('\n').len());
    }
    functions
}

fn build() -> Box<dyn LanguageAdapter> {
    Box::new(Namespaced(TextAdapter::new()))
}

static SAL: BuiltinAdapterSpec = BuiltinAdapterSpec {
    language: "sal",
    extensions: &["sal"],
    detection: Detection::OnExtensions,
    builtin: Some(Wiring::Router(build)),
    sidecar: None,
    soundness: SoundnessMode::StaticSound,
    shared_across_workers: true,
    auxiliary_files: &[],
    project_markers: &[],
};

pub(super) struct Server {
    router: Router,
    registry: Arc<RepoRegistry>,
    token: String,
    scratch: sace_host::ScratchDir,
}

impl Server {
    pub(super) fn boot(app: &str) -> Self {
        register_extra_builtin(&SAL);
        let scratch = sace_host::ScratchDir::new("sace-one-place").expect("scratch dir");
        let data_dir = scratch.path().join("data");
        let mut config = RegistryConfig::new(data_dir.clone());
        config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(config, Arc::new(SystemClock)).expect("registry");
        let registry = Arc::new(registry);
        let state = AppState::new(
            ServerConfig {
                data_dir,
                rate_limit_per_sec: 0,
                ..ServerConfig::default()
            },
            Arc::new(TokenStore::new()),
            Arc::clone(&registry),
            Arc::new(ServerMetrics::new()),
        );
        let token = state
            .auth
            .mint_token("agent", Role::Admin, vec![ALL_REPOS.to_owned()])
            .expect("token")
            .token;
        let server = Self {
            router: build_router(state),
            registry,
            token,
            scratch,
        };
        server.import("fixture", app);
        server
    }

    /// A repository `repo` with the one file `app`.
    pub(super) fn import(&self, repo: &str, app: &str) {
        let root = self.scratch.path().join(repo);
        std::fs::create_dir(&root).expect("fixture root");
        std::fs::write(root.join("app.sal"), app).expect("app.sal");
        let adapters = vec![("sal".to_owned(), vec!["builtin".to_owned()])];
        self.registry
            .import_repo_with_adapters(repo, &root, "seed", adapters)
            .expect("import");
    }

    /// The file after the edit `step` in a transaction of its own, or the refusal.
    pub(super) async fn edit(&self, step: Value) -> Result<String, String> {
        self.edit_in("fixture", step).await
    }

    pub(super) async fn edit_in(&self, repo: &str, step: Value) -> Result<String, String> {
        // A refused edit keeps the transaction, so the file can be read in it as well.
        let steps = json!({ "tx": { "auto_abort_on_error": false }, "steps": [step] });
        let staged = self.sgp(repo, &steps).await;
        let tx = json!({ "tx_id": staged["result"]["tx_id"], "auto_abort_on_error": false });
        let read = json!({ "op": "read", "path": "app.sal", "scope": "file", "bodies": true });
        let read = json!({ "tx": tx, "steps": [read, { "op": "abort" }] });
        let read = self.sgp(repo, &read).await;
        let text = &read["result"]["steps"][0]["result"]["files"]["app.sal"];
        assert!(text.is_string(), "{staged} {read}");
        let text = text.as_str().unwrap_or_default();
        if staged["ok"] == true {
            return Ok(text.to_owned());
        }
        let app = std::fs::read_to_string(self.scratch.path().join(repo).join("app.sal"));
        assert_eq!(
            text,
            app.expect("app.sal"),
            "a refused edit changed the file"
        );
        Err(staged["result"]["error"]["reason"].to_string())
    }

    async fn sgp(&self, repo: &str, body: &Value) -> Value {
        let request = Request::post(format!("/v1/repos/{repo}/sgp"))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .header("X-Sace-Session", "one-place")
            .body(Body::from(body.to_string()))
            .expect("request");
        let reply = self.router.clone().oneshot(request).await.expect("reply");
        let bytes = reply.into_body().collect().await.expect("body").to_bytes();
        serde_json::from_slice(&bytes).expect("json")
    }
}
