//! Sliding-window hot-symbol contention diagnostics (#197).

use super::{BTreeMap, PoisonError, RepoHandle, Value, json};
use sace_engine::ObjectStore;

const WINDOW_MS: u64 = 5 * 60 * 1000;
const MAX_KEYS: usize = 512;
const HOT_THRESHOLD: usize = 2;
const MAX_DIFF_PREVIEW_CHARS: usize = 1_500;
const GUIDANCE: &str = "This symbol hit repeated concurrent write conflicts; inspect head_diff_preview, land smaller slices, or split the hot symbol into smaller functions/entries.";

#[derive(Default)]
pub(super) struct HotSymbolTracker {
    entries: BTreeMap<(String, String), Vec<(u64, String)>>,
}

impl HotSymbolTracker {
    pub(super) fn record(
        &mut self,
        now_ms: u64,
        branch: &str,
        symbol_id: &str,
        session_tag: &str,
    ) -> (usize, String) {
        let cutoff = now_ms.saturating_sub(WINDOW_MS);
        self.entries.retain(|_, hits| {
            hits.retain(|(ts, _)| *ts >= cutoff);
            !hits.is_empty()
        });
        while self.entries.len() >= MAX_KEYS {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, hits)| hits.last().map_or(0, |(ts, _)| *ts))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.entries.remove(&oldest_key);
        }
        let hits = self
            .entries
            .entry((branch.to_owned(), symbol_id.to_owned()))
            .or_default();
        let previous_writer = hits
            .iter()
            .rev()
            .find(|(_, tag)| tag != session_tag)
            .map_or_else(|| session_tag.to_owned(), |(_, tag)| tag.clone());
        hits.push((now_ms, session_tag.to_owned()));
        (hits.len(), previous_writer)
    }
}

fn bounded_diff_preview(base_body: Option<&str>, head_body: Option<&str>) -> String {
    let mut out = String::new();
    let base_lines: Vec<&str> = base_body.unwrap_or_default().lines().collect();
    let head_lines: Vec<&str> = head_body.unwrap_or_default().lines().collect();
    let max_len = base_lines.len().max(head_lines.len());
    for idx in 0..max_len {
        let b = base_lines.get(idx).copied();
        let h = head_lines.get(idx).copied();
        if b == h {
            continue;
        }
        if let Some(line) = b {
            out.push('-');
            out.push_str(line);
            out.push('\n');
        }
        if let Some(line) = h {
            out.push('+');
            out.push_str(line);
            out.push('\n');
        }
        if out.chars().count() >= MAX_DIFF_PREVIEW_CHARS {
            break;
        }
    }
    if out.chars().count() > MAX_DIFF_PREVIEW_CHARS {
        out = out.chars().take(MAX_DIFF_PREVIEW_CHARS).collect();
        out.push_str("\n... [truncated]");
    }
    out
}

impl RepoHandle {
    pub(super) fn record_hot_symbol_conflicts(
        &self,
        session_key: &str,
        branch: &str,
        base_snapshot_id: &str,
        symbols: &[String],
    ) -> Option<Value> {
        let now_ms = self.sgp().clock.now_ms();
        let session_tag = crate::session_token::session_tag(session_key);
        let mut tracker = self
            .sgp()
            .hot_symbols
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut hottest: Option<(String, usize, String)> = None;
        for sid in symbols {
            let (count, writer) = tracker.record(now_ms, branch, sid, &session_tag);
            if count >= HOT_THRESHOLD && hottest.as_ref().is_none_or(|(_, best, _)| count > *best) {
                hottest = Some((sid.clone(), count, writer));
            }
        }
        drop(tracker);
        let (symbol_id, conflicts_in_window, recent_writer_session) = hottest?;
        let store = self.store();
        let base_body = store
            .get_symbol_in_snapshot(base_snapshot_id, &symbol_id)
            .ok()
            .flatten()
            .map(|sv| sv.body);
        let head_body = store
            .get_ref(branch)
            .ok()
            .and_then(|cid| store.get_commit(&cid).ok())
            .and_then(|c| {
                store
                    .get_symbol_in_snapshot(&c.snapshot_id, &symbol_id)
                    .ok()
                    .flatten()
            })
            .map(|sv| sv.body);
        let head_diff_preview = bounded_diff_preview(base_body.as_deref(), head_body.as_deref());
        Some(json!({
            "symbol_id": symbol_id,
            "conflicts_in_window": conflicts_in_window,
            "recent_writer_session": recent_writer_session,
            "head_diff_preview": head_diff_preview,
            "guidance": GUIDANCE,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{HotSymbolTracker, MAX_DIFF_PREVIEW_CHARS, WINDOW_MS, bounded_diff_preview};

    #[test]
    fn tracker_counts_within_sliding_window_and_expires_old_hits() {
        let mut tracker = HotSymbolTracker::default();
        let (c1, w1) = tracker.record(1_000, "main", "sym_hot", "sess_a");
        assert_eq!((c1, w1.as_str()), (1, "sess_a"));
        let (c2, w2) = tracker.record(2_000, "main", "sym_hot", "sess_b");
        assert_eq!((c2, w2.as_str()), (2, "sess_a"));
        let (c3, w3) = tracker.record(2_000 + WINDOW_MS + 1, "main", "sym_hot", "sess_c");
        assert_eq!((c3, w3.as_str()), (1, "sess_c"));
    }

    #[test]
    fn diff_preview_is_concise_and_bounded() {
        let base = "fn f() { old(); }\n".repeat(200);
        let head = "fn f() { new(); }\n".repeat(200);
        let preview = bounded_diff_preview(Some(&base), Some(&head));
        assert!(preview.contains("-fn f() { old(); }"));
        assert!(preview.contains("+fn f() { new(); }"));
        assert!(preview.chars().count() <= MAX_DIFF_PREVIEW_CHARS + 20);
    }
}
