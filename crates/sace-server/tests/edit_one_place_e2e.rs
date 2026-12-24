//! `edit` by path, through `/v1/repos/{repo}/sgp`, in a file that shows its symbols further to the
//! right than they are stored: text copied from one function must not change another.

#![allow(clippy::expect_used, reason = "integration test helper")]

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

const APP: &str = "\
namespace app
  function a(n)
    if n > 0
      let x = n + 1
      let y = x + 2
      return y
    end
    return n
  end

  function b(n)
    let x = n + 1
    let y = x + 2
    return y
  end
end
";

/// A stand-in for the SAL adapter: one symbol for each function of `app.sal`, stored without the
/// indentation of its namespace.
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
        _repo_root: &str,
        _rel_paths: Option<&[String]>,
        _aliases: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Snapshot, String> {
        let mut snapshot = self
            .0
            .parse_in_memory("app.txt", APP)
            .map_err(|error| format!("{error:?}"))?;
        let (_, whole) = snapshot.symbols.pop_first().ok_or("no symbol")?;
        let container = snapshot.containers.values_mut().next().ok_or("no file")?;
        "sal".clone_into(&mut container.language);
        "app.sal".clone_into(&mut container.path_meta);
        container.members.clear();
        let inner = APP.trim_start_matches("namespace app\n");
        let inner = inner.strip_suffix("end\n").ok_or("no end")?;
        for (rank, function) in (0..).zip(inner.split("\n\n")) {
            let mut symbol = whole.clone();
            symbol.symbol_id = format!("sym_{}", ["a", "b"][rank]);
            ["a", "b"][rank].clone_into(&mut symbol.display_name);
            "sal".clone_into(&mut symbol.language);
            symbol.order_rank = u64::try_from(rank).map_err(|error| error.to_string())?;
            symbol.body = function
                .lines()
                .map(|line| line.strip_prefix("  ").unwrap_or(line))
                .collect::<Vec<_>>()
                .join("\n");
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

struct Server {
    router: Router,
    token: String,
    _scratch: sace_host::ScratchDir,
}

impl Server {
    fn boot() -> Self {
        register_extra_builtin(&SAL);
        let scratch = sace_host::ScratchDir::new("sace-one-place").expect("scratch dir");
        let data_dir = scratch.path().join("data");
        let root = scratch.path().join("fixture");
        std::fs::create_dir(&root).expect("fixture root");
        std::fs::write(root.join("app.sal"), APP).expect("app.sal");
        let mut config = RegistryConfig::new(data_dir.clone());
        config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(config, Arc::new(SystemClock)).expect("registry");
        let adapters = vec![("sal".to_owned(), vec!["builtin".to_owned()])];
        registry
            .import_repo_with_adapters("fixture", &root, "seed", adapters)
            .expect("import");
        let state = AppState::new(
            ServerConfig {
                data_dir,
                ..ServerConfig::default()
            },
            Arc::new(TokenStore::new()),
            Arc::new(registry),
            Arc::new(ServerMetrics::new()),
        );
        let token = state
            .auth
            .mint_token("agent", Role::Admin, vec![ALL_REPOS.to_owned()])
            .expect("token")
            .token;
        Self {
            router: build_router(state),
            token,
            _scratch: scratch,
        }
    }

    /// The file after the edit `step` in a transaction of its own, or the refusal.
    async fn edit(&self, step: Value) -> Result<String, String> {
        let read = json!({ "op": "read", "path": "app.sal", "scope": "file", "bodies": true });
        let request = Request::post("/v1/repos/fixture/sgp")
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .header("X-Sace-Session", "one-place")
            .body(Body::from(
                json!({ "steps": [step, read, { "op": "abort" }] }).to_string(),
            ))
            .expect("request");
        let reply = self.router.clone().oneshot(request).await.expect("reply");
        let bytes = reply.into_body().collect().await.expect("body").to_bytes();
        let reply: Value = serde_json::from_slice(&bytes).expect("json");
        if reply["ok"] != true {
            return Err(reply["result"]["error"]["reason"].to_string());
        }
        let text = &reply["result"]["steps"][1]["result"]["files"]["app.sal"];
        Ok(text.as_str().expect("the file").to_owned())
    }
}

fn in_file(old: &str, new: &str) -> Value {
    json!({ "op": "edit", "path": "app.sal", "old": old, "new": new })
}

const LINES: &str = "    let x = n + 1\n    let y = x + 2\n";
const EDITED: &str = "    let x = n + 1\n    let y = x + 9\n";

/// `LINES` is in the file once, in `b`, and in the stored text of `a`.
#[tokio::test]
async fn lines_copied_from_one_function_do_not_change_another() {
    let server = Server::boot();
    assert_eq!(APP.matches(LINES).count(), 1);
    let refused = server
        .edit(in_file(LINES, EDITED))
        .await
        .expect_err("`a` or `b`");
    for part in [
        "app.sal:4, in `a`",
        "      let x = n + 1\\n      let y = x + 2",
        "app.sal:12, in `b`",
        "    let x = n + 1\\n    let y = x + 2",
    ] {
        assert!(refused.contains(part), "`{part}` in {refused}");
    }
}

#[tokio::test]
async fn an_edit_with_one_place_is_made_there() {
    let server = Server::boot();
    let in_a = APP.replacen("      let y = x + 2", "      let y = x + 9", 1);
    let in_b = APP.replace(LINES, EDITED);
    let named =
        |target: &str| json!({ "op": "edit", "target": target, "old": LINES, "new": EDITED });
    let first = |text: &str| format!("  function b(n)\n{text}");
    for (step, wanted) in [
        // The file view and more of it, the stored text, and the symbol by name.
        (in_file(&first(LINES), &first(EDITED)), &in_b),
        (
            in_file("n + 1\n  let y = x + 2", "n + 1\n  let y = x + 9"),
            &in_b,
        ),
        (
            in_file(
                &format!("  if n > 0\n{LINES}"),
                &format!("  if n > 0\n{EDITED}"),
            ),
            &in_a,
        ),
        (named("app.sal::a"), &in_a),
        (named("app.sal::b"), &in_b),
    ] {
        let shown = step.to_string();
        assert_eq!(server.edit(step).await.as_ref(), Ok(wanted), "{shown}");
    }
}

/// `    return` is stored in `a` at one place and shown in the file at two others.
#[tokio::test]
async fn a_named_symbol_can_have_two_places_as_well() {
    let server = Server::boot();
    let refused = server
        .edit(json!({
            "op": "edit", "target": "app.sal::a", "old": "    return", "new": "    give",
        }))
        .await
        .expect_err("two returns");
    assert!(
        refused.contains("app.sal:6") && refused.contains("app.sal:8"),
        "{refused}"
    );
}
