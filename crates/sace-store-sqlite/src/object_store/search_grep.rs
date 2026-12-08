//! `ObjectStore` symbol lookup, exact/BM25 search, unresolved-edge stats, and body grep methods.

use crate::codec::{decode_blob, sql_limit, trigram_and_query};
use crate::head_index::HeadIdx;
use crate::{MASK_SYM, SqliteStore, backend};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::{ObjectStore, ScoredSymbol, SearchFilter, StoreError};
use sace_model::{EdgeKind, SymbolId, SymbolVersion, VersionHash};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

impl SqliteStore {
    pub(crate) fn os_get_symbol_in_snapshot(
        &self,
        snapshot_id: &str,
        symbol_id: &str,
    ) -> Result<Option<SymbolVersion>, StoreError> {
        let conn = self.read_conn();
        match Self::resolve_sym_hash(&conn, snapshot_id, symbol_id)? {
            Some(vh) => Ok(Some(Self::load_sym_blob(&conn, &vh)?)),
            None => Ok(None),
        }
    }

    pub(crate) fn os_get_symbols_in_snapshot(
        &self,
        snapshot_id: &str,
        symbol_ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
        if symbol_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut conn = self.read_conn();
        conn.pin_transaction()?;
        Self::symbols_at(&conn, snapshot_id, symbol_ids)
    }

    pub(crate) fn symbols_at(
        conn: &Connection,
        snapshot_id: &str,
        symbol_ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
        let mut out = BTreeMap::new();
        if symbol_ids.is_empty() {
            return Ok(out);
        }
        if let Some(index) = Self::head_idx(conn, snapshot_id)? {
            return Self::indexed_symbols_at(conn, &index, symbol_ids);
        }
        let chain = Self::delta_chain(conn, snapshot_id)?;
        for sid in symbol_ids {
            if let Some(vh) = Self::resolve_sym_hash_on_chain(conn, &chain, sid)? {
                out.insert(sid.clone(), Self::load_sym_blob(conn, &vh)?);
            }
        }
        Ok(out)
    }

    pub(crate) fn os_symbol_versions_in_snapshot(
        &self,
        snapshot_id: &str,
        symbol_ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeMap<SymbolId, VersionHash>, StoreError> {
        if symbol_ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let conn = self.read_conn();
        let mut out = BTreeMap::new();
        for sid in symbol_ids {
            if let Some(vh) = Self::resolve_sym_hash(&conn, snapshot_id, sid)? {
                out.insert(sid.clone(), vh);
            }
        }
        Ok(out)
    }

    pub(crate) fn os_search_symbols_in_snapshot(
        &self,
        snapshot_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.search_exact(snapshot_id, query, &SearchFilter::new(limit))
    }

    pub(crate) fn os_search_symbols_filtered_in_snapshot(
        &self,
        snapshot_id: &str,
        query: &str,
        filter: &SearchFilter,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.search_exact(snapshot_id, query, filter)
    }

    pub(crate) fn os_search_symbols_bm25_in_snapshot(
        &self,
        snapshot_id: &str,
        query: &str,
        filter: &SearchFilter,
    ) -> Result<Vec<ScoredSymbol>, StoreError> {
        if filter.limit == 0 {
            return Ok(Vec::new());
        }
        let Some(match_q) = sace_engine::search::fts5_match_query(query) else {
            return Ok(Vec::new());
        };
        let Some((conn, idx)) = self.leased_head_idx(snapshot_id)? else {
            // Historical snapshot: rank it in memory (same columns and weights).
            let snap = self.get_snapshot(snapshot_id)?;
            return Ok(sace_engine::search::bm25_rank_snapshot(
                &snap, query, filter,
            ));
        };
        let [w_name, w_path, w_contract, w_doc] = sace_engine::search::BM25_WEIGHTS;
        // Phase 1: rank ids only (integer-keyed joins, no blob decoding) with every filter
        // applied before LIMIT. Phase 2: decode just the top `limit` blobs.
        let mut sql = format!(
            "SELECT m.symbol_id, bm25(head_search_fts, {w_name:.1}, {w_path:.1}, {w_contract:.1}, {w_doc:.1}) AS score \
             FROM head_search_fts \
             JOIN head_search_fts_ids m ON m.id = head_search_fts.rowid"
        );
        let mut args: Vec<rusqlite::types::Value> = vec![match_q.into(), idx.key.clone().into()];
        if let Some(prefix) = filter.path_prefix.as_deref().filter(|p| !p.is_empty()) {
            sql.push_str(
                " JOIN head_containers c ON c.ref_name = m.ref_name AND c.container_id = m.container_id \
                 AND c.path_meta >= ?3",
            );
            args.push(prefix.to_string().into());
            if let Some(hi) = Self::prefix_upper_bound(prefix) {
                sql.push_str(" AND c.path_meta < ?4");
                args.push(hi.into());
            }
        }
        sql.push_str(" WHERE head_search_fts MATCH ?1 AND m.ref_name = ?2");
        if !sace_engine::search::query_wants_stmt_symbols(query) {
            // Hide `__stmt_N` statement pseudo-symbols (pure noise for BM25) unless the query
            // asks for them. `substr`, never `LIKE`: `_` is a LIKE wildcard.
            let prefix = sace_engine::search::STMT_PSEUDO_PREFIX;
            let _ = write!(
                sql,
                " AND NOT EXISTS (SELECT 1 FROM head_symbols hs \
                 WHERE hs.ref_name = m.ref_name AND hs.symbol_id = m.symbol_id \
                 AND substr(hs.display_name, 1, {}) = '{prefix}')",
                prefix.len()
            );
        }
        if let Some(kind) = filter.kind.as_deref() {
            args.push(kind.to_string().into());
            let _ = write!(sql, " AND m.kind = ?{}", args.len());
        }
        args.push(sql_limit(filter.limit).into());
        let _ = write!(
            sql,
            " ORDER BY score ASC, m.symbol_id ASC LIMIT ?{}",
            args.len()
        );
        // Rank each layer with the same SQL (key in `?2`): one FTS5 table, so `bm25()` scores of
        // base and overlay rows are directly comparable. The base drops masked ids (over-fetched
        // by that many) and the layers are merged on (score, symbol_id) like the SQL order.
        let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
        let mut ranked: Vec<(String, f64, &str)> = Vec::new();
        {
            let mut stmt = conn.prepare_cached(&sql).map_err(backend)?;
            let last = args.len() - 1;
            for (key, is_base) in std::iter::once((idx.key.as_str(), true))
                .chain(idx.ov.as_deref().map(|ov| (ov, false)))
            {
                args[1] = key.to_string().into();
                if is_base {
                    args[last] = sql_limit(filter.limit.saturating_add(masked.len())).into();
                }
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(args.iter()), |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
                    })
                    .map_err(backend)?;
                for row in rows {
                    let (sid, score) = row.map_err(backend)?;
                    if !(is_base && masked.contains(&sid)) {
                        ranked.push((sid, score, key));
                    }
                }
            }
        }
        if idx.ov.is_some() {
            ranked.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
            ranked.truncate(filter.limit);
        }
        let mut blob = conn
            .prepare_cached(
                "SELECT b.payload FROM head_symbols s \
                 JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                 WHERE s.ref_name = ?1 AND s.symbol_id = ?2 AND s.alive = 1",
            )
            .map_err(backend)?;
        let mut out = Vec::with_capacity(ranked.len());
        for (sid, score, key) in ranked {
            let bytes: Option<Vec<u8>> = blob
                .query_row(params![key, sid], |r| r.get(0))
                .optional()
                .map_err(backend)?;
            if let Some(bytes) = bytes {
                out.push(ScoredSymbol {
                    symbol: decode_blob(&bytes)?,
                    // FTS5 `bm25()` is "lower is better"; expose "higher is better".
                    score: -score,
                });
            }
        }
        Ok(out)
    }

    pub(crate) fn os_unresolved_edge_stats_in_snapshot(
        &self,
        snapshot_id: &str,
        target_name: &str,
    ) -> Result<(usize, usize), StoreError> {
        let Some((conn, idx)) = self.leased_head_idx(snapshot_id)? else {
            let snap = self.get_snapshot(snapshot_id)?;
            let mut total = 0;
            let mut matching = 0;
            for (_, sv) in snap.live_symbols() {
                for e in sv.refs.iter().filter(|e| e.kind == EdgeKind::Unresolved) {
                    total += 1;
                    if sace_engine::search::unresolved_names_target(&e.to, target_name) {
                        matching += 1;
                    }
                }
            }
            return Ok((total, matching));
        };
        let mut total: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM head_unresolved_edges WHERE ref_name = ?1",
                params![idx.key],
                |r| r.get(0),
            )
            .map_err(backend)?;
        if let Some(ov) = idx.ov.as_deref() {
            // Minus the base edges of masked symbols, plus the overlay's own edges.
            let hidden: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM head_overlay_masks k \
                     JOIN head_unresolved_edges e ON e.ref_name = ?1 AND e.from_id = k.id \
                     WHERE k.ov_key = ?2 AND k.kind = ?3",
                    params![idx.key, ov, MASK_SYM],
                    |r| r.get(0),
                )
                .map_err(backend)?;
            let own: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM head_unresolved_edges WHERE ref_name = ?1",
                    params![ov],
                    |r| r.get(0),
                )
                .map_err(backend)?;
            total = total - hidden + own;
        }
        let mut matching = 0usize;
        if !target_name.is_empty() {
            let pat = format!(
                "%{}%",
                target_name
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            );
            let mut stmt = conn
                .prepare_cached(
                    "SELECT from_id, to_name FROM head_unresolved_edges \
                     WHERE ref_name = ?1 AND to_name LIKE ?2 ESCAPE '\\'",
                )
                .map_err(backend)?;
            let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
            for (key, is_base) in std::iter::once((idx.key.as_str(), true))
                .chain(idx.ov.as_deref().map(|ov| (ov, false)))
            {
                let rows = stmt
                    .query_map(params![key, pat], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(backend)?;
                for row in rows {
                    let (from, to) = row.map_err(backend)?;
                    if !(is_base && masked.contains(&from))
                        && sace_engine::search::unresolved_names_target(&to, target_name)
                    {
                        matching += 1;
                    }
                }
            }
        }
        Ok((usize::try_from(total).unwrap_or(0), matching))
    }

    pub(crate) fn os_grep_in_snapshot(
        &self,
        snapshot_id: &str,
        pattern: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.grep_filtered_in_snapshot(snapshot_id, pattern, "", limit)
    }

    pub(crate) fn os_grep_filtered_in_snapshot(
        &self,
        snapshot_id: &str,
        pattern: &str,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        let conn = self.read_conn();
        if limit == 0 {
            return Ok(Vec::new());
        }
        let idx = Self::head_idx(&conn, snapshot_id)?;
        // Trigram index path: patterns of >= 3 chars on a HEAD whose body index is synced (for an
        // overlay: its base's; the overlay's own body rows move with every write). The FTS5
        // phrase query narrows candidates; `contains` re-checks every hit so results are
        // byte-for-byte the streaming scan's (`symbol_id` order, exact case-sensitive substring).
        let fts_idx = if pattern.chars().count() < 3 {
            None
        } else if let Some(over) = idx.as_ref().filter(|i| i.ov.is_some()) {
            match Self::index_snapshot(&conn, &over.key)? {
                Some(base_sid) => Self::find_body_fts_ref(&conn, &base_sid)?
                    .filter(|k| *k == over.key)
                    .map(|_| over.clone()),
                None => None,
            }
        } else {
            Self::find_body_fts_ref(&conn, snapshot_id)?.map(|key| HeadIdx { key, ov: None })
        };
        let plan = match (fts_idx, idx) {
            (Some(fi), _) => Some((
                fi,
                // Body index rows of the layer, newest record per symbol via `head_symbols`.
                "SELECT b.payload FROM head_bodies_fts f \
                 CROSS JOIN head_bodies_fts_ids m ON m.id = f.rowid \
                 CROSS JOIN head_symbols s ON s.ref_name = m.ref_name AND s.symbol_id = m.symbol_id \
                 CROSS JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                 WHERE head_bodies_fts MATCH ?2 AND m.ref_name = ?1 AND s.alive = 1 \
                 AND (?3 = '' OR EXISTS (SELECT 1 FROM head_containers c \
                     WHERE c.ref_name = s.ref_name AND c.container_id = s.container_id \
                     AND c.path_meta >= ?3 AND (?4 IS NULL OR c.path_meta < ?4))) \
                 ORDER BY s.symbol_id ASC",
                trigram_and_query(pattern),
            )),
            // Blob payloads are zstd-compressed, so SQL `LIKE` cannot see into them: stream live
            // HEAD blobs row-by-row in `symbol_id` order, decode, and match in Rust (O(1) RAM).
            (None, Some(i)) if prefix.is_empty() => Some((
                i,
                "SELECT b.payload FROM head_symbols s \
                 JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                 WHERE s.ref_name = ?1 AND s.alive = 1 AND ?2 = '' AND ?3 = '' AND ?4 IS NULL \
                 ORDER BY s.symbol_id ASC",
                String::new(),
            )),
            (None, Some(i)) => Some((
                i,
                "SELECT b.payload FROM head_containers c INDEXED BY idx_hc_path \
                 CROSS JOIN head_symbols s INDEXED BY idx_hs_ctr \
                 ON s.ref_name = c.ref_name AND s.container_id = c.container_id \
                 CROSS JOIN symbol_blobs b ON b.version_hash = s.version_hash \
                 WHERE c.ref_name = ?1 AND ?2 = '' AND c.path_meta >= ?3 \
                 AND (?4 IS NULL OR c.path_meta < ?4) AND s.alive = 1 \
                 ORDER BY s.symbol_id ASC",
                String::new(),
            )),
            (None, None) => None,
        };
        if let Some((idx, sql, query)) = plan {
            let hi = Self::prefix_upper_bound(prefix);
            let mut stmt = conn.prepare_cached(sql).map_err(backend)?;
            let mut ov_rows: Vec<SymbolVersion> = Vec::new();
            if let Some(ov) = idx.ov.as_deref() {
                let mut rows = stmt
                    .query(params![ov, query, prefix, hi])
                    .map_err(backend)?;
                while let Some(sv) = Self::next_blob_strict(&mut rows)? {
                    ov_rows.push(sv);
                }
            }
            let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
            let mut rows = stmt
                .query(params![idx.key, query, prefix, hi])
                .map_err(backend)?;
            let mut out = Vec::new();
            Self::merge_layers(
                || Self::next_blob_strict(&mut rows),
                ov_rows,
                Self::sym_id_of,
                &masked,
                |sv| {
                    if sv.body.contains(pattern) {
                        out.push(sv);
                    }
                    Ok(out.len() < limit)
                },
            )?;
            return Ok(out);
        }
        if pattern.chars().count() >= 3
            && let Some(hits) = Self::grep_ancestor(&conn, snapshot_id, pattern, prefix, limit)?
        {
            return Ok(hits);
        }
        if !prefix.is_empty() {
            drop(conn);
            let containers = self.list_containers_in_snapshot(snapshot_id, prefix)?;
            let ids = containers.into_iter().map(|c| c.container_id).collect();
            return Ok(self
                .get_container_slice(snapshot_id, &ids)?
                .symbols
                .into_values()
                .filter(|sv| sv.body.contains(pattern))
                .take(limit)
                .collect());
        }
        Self::grep_unindexed_history(&conn, snapshot_id, pattern, limit)
    }
}
