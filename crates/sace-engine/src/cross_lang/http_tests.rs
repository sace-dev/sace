use super::http::{self, Endpoint};
use super::{contract_impacted, contract_peer_patterns, link_all_contract_edges};
use super::{extract_contract_edges, validate_cross_lang_contracts};
use sace_model::{Container, Contract, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

fn sym(id: &str, language: &str, body: &str, surface: &str) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: language.into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: format!("ctr_{language}"),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(language, surface),
        refs: BTreeSet::new(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    sv
}

fn ts(id: &str, body: &str) -> SymbolVersion {
    sym(id, "typescript", body, "")
}

/// A Laravel route statement exactly as the PHP adapter stores it (`Routes::surface`).
fn route(id: &str, body: &str, surface: &str) -> SymbolVersion {
    sym(id, "php", body, surface)
}

fn snapshot(syms: Vec<SymbolVersion>) -> Snapshot {
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for sv in syms {
        containers
            .entry(sv.container_id.clone())
            .or_insert_with(|| {
                let mut c = Container::new(
                    sv.container_id.clone(),
                    sv.language.clone(),
                    "module",
                    format!("{}.src", sv.container_id),
                    false,
                );
                c.members.clear();
                c
            })
            .members
            .push(sv.symbol_id.clone());
        symbols.insert(sv.symbol_id.clone(), sv);
    }
    let mut s = Snapshot::from_maps(symbols, containers);
    super::linker::assert_matches_per_symbol(&s);
    link_all_contract_edges(&mut s);
    s.compute_id();
    super::linker::assert_matches_per_symbol(&s);
    s
}

fn targets(snap: &Snapshot, id: &str) -> BTreeSet<SymbolId> {
    snap.symbols[id]
        .refs
        .iter()
        .filter(|e| e.kind == EdgeKind::CrossLangContract)
        .map(|e| e.to.clone())
        .collect()
}

fn ids(list: &[&str]) -> BTreeSet<SymbolId> {
    list.iter().map(|s| (*s).to_string()).collect()
}

fn keys(body: &str) -> Vec<String> {
    http::calls_in_body(body)
        .iter()
        .map(Endpoint::key)
        .collect()
}

const ASSETS: &str = "http:GET:/api/projects/*/assets";

#[test]
fn canonical_keys_normalize_methods_origins_params_query_and_slashes() {
    for (method, url) in [
        ("GET", "/api/projects/{project}/assets"),
        ("get", "/api/projects/{project?}/assets/"),
        ("Get", "/api/projects/:projectId/assets"),
        ("GET", "/api/projects/${projectId}/assets"),
        ("GET", "/api/projects/${encodeURIComponent(id)}/assets"),
        (
            "GET",
            "https://example.com/api/projects/${id}/assets?page=2#top",
        ),
        ("GET", "http://localhost:8000/api//projects/7x/../assets"),
        ("GET", "${baseUrl}/api/projects/${p.id}/assets"),
        (
            "GET",
            "${this.apiUrl}/api/projects/{project}/assets?include=meta",
        ),
        ("GET", "//cdn.example.com/api/projects/{p}/assets"),
    ] {
        let key = http::canonical_key(method, url);
        if url.contains("7x") {
            // Literal segments are kept as written (no `..` resolution, no guessing).
            assert_eq!(key.as_deref(), Some("http:GET:/api/projects/7x/../assets"));
        } else {
            assert_eq!(key.as_deref(), Some(ASSETS), "{method} {url}");
        }
    }
    assert_eq!(http::canonical_key("ANY", "/").as_deref(), Some("http:*:/"));
    assert_eq!(
        http::canonical_key("frob", "api/v1/me/").as_deref(),
        Some("http:*:/api/v1/me")
    );
    assert_eq!(
        http::canonical_key("delete", "/users/:id").as_deref(),
        Some("http:DELETE:/users/*")
    );
    assert_eq!(http::canonical_key("GET", "${url}"), None);
    assert_eq!(http::canonical_key("GET", "${base}?q=1"), None);
}

#[test]
fn provider_endpoints_read_route_lines_of_any_code_contract() {
    let r = route(
        "stmt",
        "Route::apiResource('posts', PostController::class);",
        "DELETE /api/posts/{post} -> App\\Http\\Controllers\\PostController@destroy [posts.destroy]\n\
         GET /api/posts -> App\\Http\\Controllers\\PostController@index [posts.index]\n\
         GET|HEAD /api/posts/{post}/{slug?} -> Closure\n\
         ANY /fallback -> Closure\n\
         pub fn helper(x: u32) -> u32\n\
         GET relative -> Closure",
    );
    let got: Vec<String> = http::provider_endpoints(&r)
        .iter()
        .map(Endpoint::key)
        .collect();
    assert_eq!(
        got,
        vec![
            "http:*:/fallback",
            "http:DELETE:/api/posts/*",
            "http:GET:/api/posts",
            "http:GET:/api/posts/*",
            "http:GET:/api/posts/*/*",
            "http:HEAD:/api/posts/*",
            "http:HEAD:/api/posts/*/*",
        ]
    );
    // Prose / data surfaces are never route tables.
    let md = sym("doc", "markdown", "", "GET /api/posts -> list posts");
    assert!(http::provider_endpoints(&md).is_empty());
    let mut dead = r.clone();
    dead.alive = false;
    assert!(http::provider_endpoints(&dead).is_empty());
}

#[test]
fn client_calls_fetch_axios_angular_request_and_concatenation() {
    assert_eq!(
        keys(
            "export async function fetchProjectAssets(projectId: number): Promise<Asset[]> {\n  \
             const res = await fetch(`/api/projects/${projectId}/assets`);\n  return res.json();\n}"
        ),
        vec![ASSETS]
    );
    assert_eq!(
        keys("fetch('/api/projects', { method: 'POST', body: JSON.stringify(p) })"),
        vec!["http:POST:/api/projects"]
    );
    assert_eq!(
        keys("fetch(\"/api/projects\", { headers: { Accept: 'x' } })"),
        vec!["http:GET:/api/projects"]
    );
    // Non-literal or spread options: the method is unknown (`*`), never guessed.
    assert_eq!(keys("fetch('/api/a', opts)"), vec!["http:*:/api/a"]);
    assert_eq!(keys("fetch('/api/a', { ...opts })"), vec!["http:*:/api/a"]);
    assert_eq!(keys("fetch('/api/a', { method })"), vec!["http:*:/api/a"]);
    assert_eq!(
        keys("return axios.post('/api/projects/' + id + '/assets', data);"),
        vec!["http:POST:/api/projects/*/assets"]
    );
    assert_eq!(
        keys(
            "getAssets(id: number) { return this.http.get<Asset[]>(`${this.apiUrl}/projects/${id}/assets`); }"
        ),
        vec!["http:GET:/projects/*/assets"]
    );
    assert_eq!(
        keys("this.http.request<void>('PATCH', `/api/x/${id}`, { body })"),
        vec!["http:PATCH:/api/x/*"]
    );
    assert_eq!(
        keys("apiClient.request({ url: '/projects/1', method: 'delete' })"),
        vec!["http:DELETE:/projects/1"]
    );
    assert_eq!(
        keys("axios({ method: 'put', url: `/api/a/${id}` })"),
        vec!["http:PUT:/api/a/*"]
    );
    assert_eq!(keys("axios('/api/a')"), vec!["http:GET:/api/a"]);
    assert_eq!(
        keys("const url = `/api/projects/${id}/assets`;\nconst r = await fetch(url);"),
        vec![ASSETS]
    );
    assert_eq!(
        keys("const base = '/api';\nreturn api.delete(base + '/assets/' + id)"),
        vec!["http:DELETE:/api/assets/*"]
    );
    // Query strings and a glued query-suffix interpolation are dropped.
    assert_eq!(
        keys("fetch(`/api/assets?page=${p}`); ky.get(`/api/assets${qs}`)"),
        vec!["http:GET:/api/assets"]
    );
    // External URLs are scanned (unmatched later, so harmless).
    assert_eq!(
        keys("fetch('https://api.github.com/repos/a/b')"),
        vec!["http:GET:/repos/a/b"]
    );
}

#[test]
fn scanner_ignores_comments_strings_non_urls_and_declarations() {
    for body in [
        "// fetch('/api/commented')\n/* axios.get('/api/block') */ return 1;",
        "const s = \"fetch('/api/in-string')\"; const t = 'axios.get(`/api/x`)';",
        "map.get('key'); cache.delete(\"token\"); params.get('a b/c');",
        "async fetch(url: string) { return url; }",
        "fetch(url); axios.get(this.endpoint); http.get(`${base}`);",
        "fetch(`${id}`); api.get('/' + id); api.get(`/${a}/${b}`);",
        "socket.get('ws://host/a'); x.get('./relative/file');",
    ] {
        assert!(
            http::calls_in_body(body).is_empty(),
            "{body}: {:?}",
            keys(body)
        );
    }
}

#[test]
fn scanner_never_panics_on_hostile_input() {
    let deep = format!("fetch(`{}`)", "${`".repeat(5000));
    for body in [
        "fetch(",
        "fetch('/api/€ü/ñ",
        "axios.get<",
        "axios.get<<<<(",
        "`${{{{",
        "fetch(`/a/${'`'}/${\"}\"}`)",
        "/* unterminated",
        "a.get('/x', { method: 'post' ))))",
        "const = ; let x = = '/api/x'; var y =>",
        "é'\u{1}\u{1}/\u{1}(fetch('\u{1}/api/\u{1}'))",
        deep.as_str(),
    ] {
        let _ = http::calls_in_body(body);
        let _ = http::canonical_key("get", body);
    }
}

fn laravel() -> Vec<SymbolVersion> {
    vec![
        route(
            "php_assets",
            "Route::get('/projects/{project}/assets', [ProjectAssetController::class, 'index']);",
            "GET /api/projects/{project}/assets -> App\\Http\\Controllers\\ProjectAssetController@index [projects.assets.index]",
        ),
        route(
            "php_featured",
            "Route::get('/projects/featured', FeaturedProjects::class);",
            "GET /api/projects/featured -> App\\Http\\Controllers\\FeaturedProjects@__invoke",
        ),
        route(
            "php_project",
            "Route::get('/projects/{project}', [ProjectController::class, 'show']);",
            "GET /api/projects/{project} -> App\\Http\\Controllers\\ProjectController@show",
        ),
        route(
            "php_spa",
            "Route::get('/{any}', SpaController::class)->where('any', '.*');",
            "GET /{any} -> App\\Http\\Controllers\\SpaController@__invoke",
        ),
    ]
}

#[test]
fn clients_link_to_the_most_specific_matching_route_only() {
    let mut syms = laravel();
    syms.extend([
        ts(
            "fetchProjectAssets",
            "fetch(`/api/projects/${projectId}/assets`)",
        ),
        ts(
            "angularAssets",
            "this.http.get<Asset[]>(`${this.apiUrl}/projects/${id}/assets`)",
        ),
        ts("featured", "fetch('/api/projects/featured')"),
        ts("byId", "fetch(`/api/projects/${id}`)"),
        ts("literalId", "fetch('/api/projects/42/assets?x=1')"),
        ts(
            "postAssets",
            "axios.post(`/api/projects/${id}/assets`, body)",
        ),
        ts("health", "fetch('/health')"),
        ts("external", "fetch('https://api.github.com/repos/a/b')"),
        ts("noCalls", "return 1 + 2;"),
    ]);
    let snap = snapshot(syms);
    assert_eq!(targets(&snap, "fetchProjectAssets"), ids(&["php_assets"]));
    assert_eq!(
        targets(&snap, "angularAssets"),
        ids(&["php_assets"]),
        "base-relative /api"
    );
    assert_eq!(targets(&snap, "featured"), ids(&["php_featured"]));
    assert_eq!(targets(&snap, "byId"), ids(&["php_project"]));
    assert_eq!(targets(&snap, "literalId"), ids(&["php_assets"]));
    // Method mismatch, catch-all `/{any}` and external URLs never link.
    for none in ["postAssets", "health", "external", "noCalls"] {
        assert!(
            targets(&snap, none).is_empty(),
            "{none}: {:?}",
            targets(&snap, none)
        );
    }
    // Providers never get edges; `callers` / impact of a route reach its clients.
    assert!(targets(&snap, "php_assets").is_empty());
    let impacted = contract_impacted(&snap, &"php_assets".to_string());
    assert!(impacted.contains("fetchProjectAssets") && impacted.contains("angularAssets"));
    // HTTP edges never turn into validation diagnostics, matched or not.
    let all: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();
    assert_eq!(validate_cross_lang_contracts(&snap, &all), Ok(()));
    // The incremental path (`analyze_symbol`) re-derives exactly the import-time edges.
    for (sid, sv) in &snap.symbols {
        let fresh: BTreeSet<SymbolId> = extract_contract_edges(&snap, sv)
            .into_iter()
            .map(|e| e.to)
            .collect();
        assert_eq!(fresh, targets(&snap, sid), "{sid}");
    }
}

#[test]
fn base_relative_fallback_needs_a_literal_beyond_the_mount() {
    let snap = snapshot(vec![
        route(
            "p_v1",
            "Route::get('me', Me::class);",
            "GET /api/v1/me -> Me@__invoke",
        ),
        route(
            "p_any",
            "Route::get('{slug}', Page::class);",
            "GET /api/{slug} -> Page@__invoke",
        ),
        route(
            "p_root",
            "Route::get('/me', Me::class);",
            "GET /me -> Me@__invoke",
        ),
        ts("me", "api.get('/me')"),
        ts("v1", "client.get('/v1/me')"),
        ts("slug", "client.get('/about')"),
    ]);
    // Exact path wins over the `/api` fallback.
    assert_eq!(targets(&snap, "me"), ids(&["p_root"]));
    assert_eq!(targets(&snap, "v1"), ids(&["p_v1"]));
    // `/api/{slug}` minus its mount is a bare `/*`: never a match.
    assert!(targets(&snap, "slug").is_empty());
    let only_api = snapshot(vec![
        route(
            "p_v1",
            "Route::get('me', Me::class);",
            "GET /api/v1/me -> Me@__invoke",
        ),
        ts("me", "api.get('/me')"),
    ]);
    assert_eq!(targets(&only_api, "me"), ids(&["p_v1"]), "/api/v<N> mount");
}

#[test]
fn seed_patterns_find_route_definitions_by_their_last_literal_segment() {
    let client = ts("c", "fetch(`/api/projects/${id}/assets/${a}`)");
    let seeds = contract_peer_patterns(&client);
    for body in [
        "Route::get('/projects/{project}/assets/{asset}', [A::class, 'show']);",
        "Route::apiResource('projects.assets', A::class);",
        "Route::prefix('assets')->group(function () { Route::get('{asset}', A::class); });",
        "Route::get(\"assets/{asset}\", A::class);",
    ] {
        assert!(
            seeds.iter().any(|p| body.contains(p.as_str())),
            "{body}: {seeds:?}"
        );
    }
    assert!(contract_peer_patterns(&ts("n", "return 1;")).is_empty());
    let php = route("p", "fetch('/api/x')", "GET /api/x -> X@y");
    assert!(
        contract_peer_patterns(&php).is_empty(),
        "only JS/TS bodies are clients"
    );
}

#[test]
fn provides_http_lines_serve_routes_with_angle_params() {
    let api = sym(
        "rs_api",
        "rust",
        "fn api() {}",
        "fn api()\nprovides http:GET:/api/orders/<int:id>\nprovides http:post:/api/orders\nconsumes env:X",
    );
    assert_eq!(
        http::provider_endpoints(&api),
        vec![
            Endpoint {
                method: "GET".into(),
                path: "/api/orders/*".into(),
            },
            Endpoint {
                method: "POST".into(),
                path: "/api/orders".into(),
            },
        ]
    );
    let snap = snapshot(vec![
        api,
        ts("one", "fetch(`/api/orders/${id}`)"),
        ts("add", "axios.post('/api/orders', o)"),
    ]);
    assert_eq!(targets(&snap, "one"), ids(&["rs_api"]));
    assert_eq!(targets(&snap, "add"), ids(&["rs_api"]));
    assert_eq!(
        http::normalize_path("/users/<id>/posts").as_deref(),
        Some("/users/*/posts")
    );
    for seed in ["/orders/:", "/orders/<", "/orders/{"] {
        assert!(
            http::path_seeds("/api/orders/*").iter().any(|s| s == seed),
            "{seed}"
        );
    }
}
