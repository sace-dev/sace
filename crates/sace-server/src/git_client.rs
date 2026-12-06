//! Client side of the Git sync REST surface behind `sace-server git status|pull` (issue #58).
//!
//! `GET /v1/repos/<repo>/git/status` and `POST /v1/repos/<repo>/git/pull` travel over the same
//! Bearer-authenticated hyper + rustls client as hosted SGP and `apply-delta`
//! ([`HttpClient::request_json`]); no extra HTTP stack. A pull that does not merge (HTTP `409`
//! or `merged: false`) is reported as [`GitPullOutcome::merged`] `== false` with the exact
//! conflicting `symbol_id`s, so callers (the CLI, hooks, scripts) can fail loudly.

use crate::http_client::{HttpClient, HttpClientConfig, HttpClientError};
use http::StatusCode;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// Default `--target-ref`: the SACE ref a pull merges into.
pub const DEFAULT_TARGET_REF: &str = "main";

/// Default `--tracking-ref`: the SACE ref mirroring the fetched Git branch.
pub const DEFAULT_TRACKING_REF: &str = "origin-main";

/// Default `--remote` a pull fetches from.
pub const DEFAULT_REMOTE: &str = "origin";

/// Default `--branch` a pull fetches.
pub const DEFAULT_BRANCH: &str = "main";

/// Upper bound of a refusal body echoed into a [`ProxyError::Status`].
const MAX_ERROR_BODY_CHARS: usize = 512;

/// `GET /v1/repos/<repo>/git/status` parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitStatusRequest {
    pub repo: String,
    pub target_ref: String,
    /// `None` leaves it to the server: the repo's `[bridges.git]` (#142), else `origin-main`.
    pub tracking_ref: Option<String>,
}

impl GitStatusRequest {
    /// Origin-relative request target; the repo segment and every query value are
    /// percent-encoded.
    pub fn path(&self) -> String {
        let mut path = format!(
            "/v1/repos/{}/git/status?target_ref={}",
            encode_component(&self.repo),
            encode_component(&self.target_ref),
        );
        if let Some(tracking) = &self.tracking_ref {
            path.push_str("&tracking_ref=");
            path.push_str(&encode_component(tracking));
        }
        path
    }
}

/// `POST /v1/repos/<repo>/git/pull` parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPullRequest {
    pub repo: String,
    /// `remote` / `branch` / `tracking_ref`: `None` leaves the field to the server, which applies
    /// the repo's `[bridges.git]` (#142), else `origin` / `main` / `origin-main`.
    pub remote: Option<String>,
    pub branch: Option<String>,
    pub tracking_ref: Option<String>,
    pub target_ref: String,
    /// Import this Git commit SHA instead of the fetched branch tip.
    pub from: Option<String>,
    /// Fetch `remote`/`branch` before importing (`--no-fetch` clears it).
    pub fetch: bool,
}

impl GitPullRequest {
    /// Origin-relative request target (the repo segment percent-encoded).
    pub fn path(&self) -> String {
        format!("/v1/repos/{}/git/pull", encode_component(&self.repo))
    }

    /// JSON body: `target_ref`, `fetch`, plus `remote`, `branch`, `tracking_ref` and `from` when
    /// set.
    pub fn body(&self) -> Value {
        let mut body = Map::new();
        for (key, value) in [
            ("remote", &self.remote),
            ("branch", &self.branch),
            ("tracking_ref", &self.tracking_ref),
        ] {
            if let Some(value) = value {
                body.insert(key.to_string(), Value::String(value.clone()));
            }
        }
        body.insert(
            "target_ref".to_string(),
            Value::String(self.target_ref.clone()),
        );
        body.insert("fetch".to_string(), Value::Bool(self.fetch));
        if let Some(from) = &self.from {
            body.insert("from".to_string(), Value::String(from.clone()));
        }
        Value::Object(body)
    }
}

/// A `git pull` the server answered with JSON (any 2xx, or `409 Conflict`).
#[derive(Debug, Clone, PartialEq)]
pub struct GitPullOutcome {
    /// HTTP status of the reply.
    pub status: u16,
    /// `true` only for a 2xx reply that says neither `"merged": false` (top level or in
    /// `report`) nor `"ok": false`.
    pub merged: bool,
    /// Every distinct conflicting `symbol_id` the reply lists, sorted.
    pub conflicts: Vec<String>,
    /// The reply verbatim.
    pub body: Value,
}

/// `GET <cfg.endpoint_url>/v1/repos/<repo>/git/status`; any non-2xx reply is an error.
pub async fn git_status(
    cfg: &HttpClientConfig,
    request: &GitStatusRequest,
) -> Result<Value, HttpClientError> {
    let client = HttpClient::new(cfg)?;
    let target = join_url(&cfg.endpoint_url, &request.path());
    let (status, body) = client.request_json(&target, None).await?;
    if status.is_success() {
        Ok(body)
    } else {
        Err(refusal(status, target, &body))
    }
}

/// `POST <cfg.endpoint_url>/v1/repos/<repo>/git/pull`. A 2xx or `409` reply is an outcome (see
/// [`GitPullOutcome::merged`]); any other non-2xx reply is an error.
pub async fn git_pull(
    cfg: &HttpClientConfig,
    request: &GitPullRequest,
) -> Result<GitPullOutcome, HttpClientError> {
    let client = HttpClient::new(cfg)?;
    let target = join_url(&cfg.endpoint_url, &request.path());
    let (status, body) = client.request_json(&target, Some(&request.body())).await?;
    pull_outcome(status, target, body)
}

/// Classify a pull reply: 2xx / `409` become a [`GitPullOutcome`], anything else an error.
fn pull_outcome(
    status: StatusCode,
    target: String,
    body: Value,
) -> Result<GitPullOutcome, HttpClientError> {
    if !status.is_success() && status != StatusCode::CONFLICT {
        return Err(refusal(status, target, &body));
    }
    let merged = status.is_success() && !reports_not_merged(&body);
    Ok(GitPullOutcome {
        status: status.as_u16(),
        merged,
        conflicts: conflict_symbol_ids(&body),
        body,
    })
}

/// Whether `body` says the pull did not merge: `"merged": false` at the top level or in the
/// `report` the real endpoint wraps its `PullReport` in, or `"ok": false`.
fn reports_not_merged(body: &Value) -> bool {
    let not_merged = |v: &Value| v.get("merged").and_then(Value::as_bool) == Some(false);
    not_merged(body)
        || body.get("report").is_some_and(not_merged)
        || body.get("ok").and_then(Value::as_bool) == Some(false)
}

/// Every distinct `symbol_id` listed under any `conflicts` key of `body` (at any depth), sorted.
/// Entries may be bare id strings, objects carrying a `symbol_id`, or externally tagged
/// `MergeConflict`s (`{"SymbolConflict": {"symbol_id": ..}}`, as in a real `PullReport`).
pub fn conflict_symbol_ids(body: &Value) -> Vec<String> {
    let mut ids = BTreeSet::new();
    collect_conflicts(body, &mut ids);
    ids.into_iter().collect()
}

fn collect_conflicts(value: &Value, ids: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if key == "conflicts" {
                    collect_conflict_entries(child, ids);
                }
                collect_conflicts(child, ids);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_conflicts(item, ids);
            }
        }
        _ => {}
    }
}

fn collect_conflict_entries(entries: &Value, ids: &mut BTreeSet<String>) {
    let mut take = |entry: &Value| match entry {
        Value::String(id) => {
            ids.insert(id.clone());
        }
        Value::Object(fields) => {
            let tagged = match fields.values().next() {
                Some(inner) if fields.len() == 1 => inner.get("symbol_id"),
                _ => None,
            };
            if let Some(Value::String(id)) = fields.get("symbol_id").or(tagged) {
                ids.insert(id.clone());
            }
        }
        _ => {}
    };
    match entries {
        Value::Array(items) => items.iter().for_each(&mut take),
        single => take(single),
    }
}

fn refusal(status: StatusCode, url: String, body: &Value) -> HttpClientError {
    HttpClientError::Status {
        status: status.as_u16(),
        url,
        body: body
            .to_string()
            .chars()
            .take(MAX_ERROR_BODY_CHARS)
            .collect(),
    }
}

/// `base` (e.g. `https://host:8443`, optionally with a path prefix) joined with an
/// origin-relative `path`.
fn join_url(base: &str, path: &str) -> String {
    format!("{}{path}", base.trim_end_matches('/'))
}

/// RFC 3986 percent-encoding of everything but unreserved characters.
pub(crate) fn encode_component(raw: &str) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(DIGITS[usize::from(byte >> 4)]));
            out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        GitPullRequest, GitStatusRequest, conflict_symbol_ids, encode_component, join_url,
        pull_outcome,
    };
    use crate::http_client::HttpClientError;
    use http::StatusCode;
    use serde_json::json;

    fn pull(from: Option<&str>, fetch: bool) -> GitPullRequest {
        GitPullRequest {
            repo: "my repo".to_string(),
            remote: Some("origin".to_string()),
            branch: Some("main".to_string()),
            tracking_ref: Some("origin-main".to_string()),
            target_ref: "main".to_string(),
            from: from.map(ToString::to_string),
            fetch,
        }
    }

    #[test]
    fn paths_percent_encode_repo_and_query_values() {
        assert_eq!(encode_component("a-Z_0.~"), "a-Z_0.~");
        assert_eq!(encode_component("a b/c&d=é"), "a%20b%2Fc%26d%3D%C3%A9");
        let status = GitStatusRequest {
            repo: "sace".to_string(),
            target_ref: "main".to_string(),
            tracking_ref: Some("origin/main&x".to_string()),
        };
        assert_eq!(
            status.path(),
            "/v1/repos/sace/git/status?target_ref=main&tracking_ref=origin%2Fmain%26x"
        );
        let server_default = GitStatusRequest {
            tracking_ref: None,
            ..status
        };
        assert_eq!(
            server_default.path(),
            "/v1/repos/sace/git/status?target_ref=main"
        );
        assert_eq!(pull(None, true).path(), "/v1/repos/my%20repo/git/pull");
        assert_eq!(join_url("https://h:8443/", "/v1/x"), "https://h:8443/v1/x");
        assert_eq!(join_url("http://h/pfx", "/v1/x"), "http://h/pfx/v1/x");
    }

    #[test]
    fn pull_body_carries_every_field_and_from_only_when_set() {
        assert_eq!(
            pull(None, false).body(),
            json!({"remote": "origin", "branch": "main", "tracking_ref": "origin-main",
                   "target_ref": "main", "fetch": false})
        );
        assert_eq!(pull(Some("abc123"), true).body()["from"], "abc123");
        let server_defaults = GitPullRequest {
            remote: None,
            branch: None,
            tracking_ref: None,
            ..pull(None, true)
        };
        assert_eq!(
            server_defaults.body(),
            json!({"target_ref": "main", "fetch": true})
        );
        assert_eq!(pull(Some("abc123"), true).body()["fetch"], true);
    }

    #[test]
    fn conflict_ids_are_collected_from_strings_and_objects_at_any_depth() {
        let body = json!({
            "merged": false,
            "conflicts": [{"symbol_id": "sym_b", "reason": "both edited"}, "sym_a", 7],
            "error": {"details": {"conflicts": {"symbol_id": "sym_c"}}},
            "other": ["sym_not_a_conflict"]
        });
        assert_eq!(conflict_symbol_ids(&body), ["sym_a", "sym_b", "sym_c"]);
        assert!(conflict_symbol_ids(&json!({"merged": true})).is_empty());
    }

    #[test]
    fn real_rest_pull_shapes_report_nested_merged_and_tagged_conflicts() {
        let url = "http://h/v1/repos/r/git/pull".to_string();
        let clean = json!({"ok": true, "repo": "r",
                           "report": {"merged": true, "outcome": "merged", "conflicts": []}});
        let ok = pull_outcome(StatusCode::OK, url.clone(), clean).unwrap();
        assert!(ok.merged && ok.conflicts.is_empty());
        let conflict = json!({
            "ok": false,
            "error": {"code": "merge_conflict", "message": "1 conflict(s)"},
            "repo": "r",
            "report": {"merged": false, "outcome": "conflicted", "conflicts": [
                {"SymbolConflict": {"symbol_id": "sym_app__sym_05", "competing_commits": ["c1"]}},
                {"SemanticConflict": [{"message": "no symbol id here"}]}
            ]}
        });
        let refused = pull_outcome(StatusCode::CONFLICT, url.clone(), conflict).unwrap();
        assert!(!refused.merged);
        assert_eq!(refused.conflicts, ["sym_app__sym_05"]);
        let nested_false = json!({"ok": true, "report": {"merged": false, "conflicts": []}});
        assert!(
            !pull_outcome(StatusCode::OK, url, nested_false)
                .unwrap()
                .merged
        );
    }

    #[test]
    fn pull_outcome_fails_closed_on_409_or_merged_false() {
        let url = "http://h/v1/repos/r/git/pull".to_string();
        let ok = pull_outcome(StatusCode::OK, url.clone(), json!({"merged": true})).unwrap();
        assert!(ok.merged && ok.conflicts.is_empty());
        let silent =
            pull_outcome(StatusCode::OK, url.clone(), json!({"up_to_date": true})).unwrap();
        assert!(silent.merged);
        let not_merged =
            pull_outcome(StatusCode::OK, url.clone(), json!({"merged": false})).unwrap();
        assert!(!not_merged.merged);
        let conflict = pull_outcome(
            StatusCode::CONFLICT,
            url.clone(),
            json!({"merged": true, "conflicts": ["sym_x"]}),
        )
        .unwrap();
        assert!(!conflict.merged);
        assert_eq!(conflict.status, 409);
        assert_eq!(conflict.conflicts, ["sym_x"]);
        let denied = pull_outcome(StatusCode::FORBIDDEN, url, json!({"error": "no"}));
        assert!(matches!(
            denied,
            Err(HttpClientError::Status { status: 403, .. })
        ));
    }
}
