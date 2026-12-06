use std::collections::{BTreeMap, BTreeSet};

use sace_engine::ObjectStore;
use serde_json::{Value, json};

use super::{RepoHandle, SgpInner, TxHandle, TxPresence};

fn sanitize_tx_intent(raw: &str) -> Option<String> {
    if raw.contains(crate::auth::TOKEN_PREFIX) || raw.contains("s1.") {
        return None;
    }
    let intent: String = raw
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| {
            !c.is_control()
                && !matches!(
                    *c,
                    '\u{200b}'..='\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2060}'..='\u{206f}'
                        | '\u{feff}'
                )
        })
        .skip_while(|c| *c == ' ')
        .take(120)
        .collect();
    (!intent.trim_end().is_empty()).then(|| intent.trim_end().to_owned())
}

pub(super) fn staged_container_paths(store: &dyn ObjectStore, tx: &TxHandle) -> BTreeSet<String> {
    let ids = tx
        .writes
        .values()
        .map(|symbol| symbol.container_id.clone())
        .chain(tx.order_touched.iter().cloned())
        .chain(tx.container_bases.keys().cloned())
        .chain(tx.deleted_containers.iter().cloned())
        .collect::<BTreeSet<_>>();
    let base = if ids.is_empty() {
        BTreeMap::new()
    } else {
        store
            .get_containers_in_snapshot(&tx.base_snapshot_id, &ids)
            .unwrap_or_default()
    };
    base.into_values()
        .map(|container| container.path_meta)
        .chain(
            tx.container_writes
                .values()
                .map(|container| container.path_meta.clone()),
        )
        .collect()
}

fn presence_intent(presence: &TxPresence) -> &str {
    presence
        .intent
        .as_deref()
        .or_else(|| presence.containers.first().map(String::as_str))
        .unwrap_or("No staged changes")
}

fn sibling_presences(inner: &SgpInner, tx_id: u64) -> impl Iterator<Item = &TxPresence> {
    let own = inner
        .presence
        .get(&tx_id)
        .filter(|_| inner.server.commit_engine().active_tx(tx_id).is_some());
    inner.presence.iter().filter_map(move |(id, sibling)| {
        (*id != tx_id
            && own.is_some_and(|own| own.branch == sibling.branch)
            && inner.server.commit_engine().active_tx(*id).is_some())
        .then_some(sibling)
    })
}

pub(super) fn active_sibling_summaries(inner: &SgpInner, tx_id: u64) -> Vec<Value> {
    sibling_presences(inner, tx_id)
        .take(8)
        .map(|sibling| {
            json!({
                "session_id": sibling.session_tag,
                "intent": presence_intent(sibling),
                "containers": sibling.containers.iter().take(4).collect::<Vec<_>>(),
                "staged_count": sibling.symbol_ids.len(),
            })
        })
        .collect()
}

pub(super) fn tx_presence(
    tx: &TxHandle,
    session_key: &str,
    intent: Option<&str>,
    containers: BTreeSet<String>,
) -> TxPresence {
    TxPresence {
        session_tag: crate::session_token::session_tag(session_key),
        branch: tx.target_ref.clone(),
        intent: intent.and_then(sanitize_tx_intent),
        symbol_ids: tx.writes.keys().cloned().collect(),
        containers,
    }
}

#[cfg(test)]
#[test]
fn presence_intents_are_bounded_display_text() {
    assert_eq!(
        sanitize_tx_intent("\n Fix\tstaging\u{202e} "),
        Some("Fix staging".into())
    );
    assert_eq!(sanitize_tx_intent(&"é".repeat(121)), Some("é".repeat(120)));
    assert_eq!(sanitize_tx_intent(" \u{0000} "), None);
    assert_eq!(sanitize_tx_intent("Token sace_tok_example"), None);
    assert_eq!(sanitize_tx_intent("Session s1.example"), None);
}

pub(super) fn in_flight_overlaps(
    inner: &SgpInner,
    tx_id: u64,
    changed: &BTreeSet<String>,
) -> Vec<sace_engine::warnings::InFlightOverlap> {
    if changed.is_empty() {
        return Vec::new();
    }
    sibling_presences(inner, tx_id)
        .flat_map(|sibling| {
            changed.intersection(&sibling.symbol_ids).map(move |id| {
                sace_engine::warnings::InFlightOverlap {
                    symbol_id: id.clone(),
                    sibling_session_id: sibling.session_tag.clone(),
                    sibling_intent: presence_intent(sibling).to_owned(),
                    hint: "Coordinate with this session before running tests or committing.".into(),
                }
            })
        })
        .take(5)
        .collect()
}

/// Explicit stage targets include writes that repeat a transaction's existing version.
pub(super) fn staged_symbol_arguments<'a>(tool: &str, args: &'a Value) -> BTreeSet<&'a str> {
    let target = |tool, args: &'a Value| match tool {
        "write_symbol" | "replace_in_symbol" | "delete_symbol" | "rename_symbol"
        | "move_symbol" => args.get("symbol_id").and_then(Value::as_str),
        _ => None,
    };
    if tool == "stage_batch" {
        args["ops"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|op| target(op["op"].as_str()?, op))
            .collect()
    } else {
        target(tool, args).into_iter().collect()
    }
}

impl RepoHandle {
    pub(crate) fn active_tx_siblings(&self, tx_id: u64) -> Vec<Value> {
        active_sibling_summaries(&self.sgp().lock(), tx_id)
    }
}
