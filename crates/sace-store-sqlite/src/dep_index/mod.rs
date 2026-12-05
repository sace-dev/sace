//! Read-only, lockfile-keyed index of EXTERNAL dependency symbols (`vendor/`, `node_modules/`,
//! `.venv/`), kept in its own `SQLite` cache database, apart from the repository store.
//!
//! - **Key:** SHA-256 over every present lockfile (`composer.lock`, `package-lock.json`,
//!   `pnpm-lock.yaml`, `yarn.lock`, `Cargo.lock`, `poetry.lock`, `uv.lock`, `requirements.txt`)
//!   tagged with its ecosystem and [`DEP_INDEX_FORMAT`]. The cache file is
//!   `<cache_dir>/deps-<sha256 prefix>.sace-deps.db`.
//! - **Isolation:** the cache never lives in the repo store's snapshot tables, so `commit`,
//!   `export_git`, `gc_sweep` and snapshots cannot see it. Every query handle is opened with
//!   `SQLITE_OPEN_READ_ONLY`, so no transaction can mutate a dependency symbol.
//! - **Cache hit:** an existing file whose `dep_meta.lockfile_hash` matches the key is opened
//!   read-only without re-indexing. A miss builds into a temp file and renames it into place.
//! - **Extractors:** small, panic-free, line-oriented scanners (no subprocess). Comments and
//!   string literals are masked first, so braces and keywords inside them never count:
//!   - PHP `vendor/<vendor>/<pkg>/src/**/*.php`: classes, interfaces, traits, enums, functions,
//!     public and protected methods, and their `PHPDoc`.
//!   - TypeScript `node_modules/**/*.d.ts`: exported or ambient functions, classes,
//!     interfaces, type aliases, enums and `const` / `let` / `var`, and their `JSDoc`. Files
//!     are read package-fair (round-robin across packages, shallowest first), so the file
//!     budget never starves packages late in the alphabet.
//!   - Python `.venv/**/site-packages/**/*.pyi|*.py` (a `.pyi` stub shadows its `.py`):
//!     top-level classes and functions, and their docstrings.
//!
//! Walks are bounded by [`DepLimits`] (files, bytes per file, total bytes and body size), so a
//! huge monorepo stays fast and bounded in RAM.

mod collect;
mod extract;

#[cfg(test)]
mod tests;

use collect::collect_symbols;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use sace_engine::search::{
    BM25_WEIGHTS, contract_tokens, doc_tokens, fts5_match_query, name_tokens, path_tokens,
    reciprocal_rank_fusion,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

/// On-disk format version. It is part of the cache key, so changing an extractor or the schema
/// invalidates every older cache file.
pub const DEP_INDEX_FORMAT: u32 = 2;

/// Every dependency symbol id starts with this prefix (`dep:<ecosystem>:<package>:<path>#<name>`).
pub const DEP_SYMBOL_PREFIX: &str = "dep:";

/// Whether `symbol_id` names a dependency-index symbol rather than a repository symbol.
pub fn is_dep_symbol_id(symbol_id: &str) -> bool {
    symbol_id.starts_with(DEP_SYMBOL_PREFIX)
}

/// A dependency-index failure (I/O or `SQLite`), as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepIndexError(pub String);

impl fmt::Display for DepIndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "dependency index: {}", self.0)
    }
}

impl std::error::Error for DepIndexError {}

impl From<rusqlite::Error> for DepIndexError {
    fn from(e: rusqlite::Error) -> Self {
        Self(format!("sqlite: {e}"))
    }
}

/// An I/O failure as a [`DepIndexError`].
fn io_error(e: &std::io::Error) -> DepIndexError {
    DepIndexError(format!("io: {e}"))
}

/// A package ecosystem whose lockfile keys the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Ecosystem {
    /// Composer (`composer.lock`, `vendor/`).
    Php,
    /// npm / pnpm / yarn (`node_modules/`).
    Node,
    /// Poetry / uv / pip (`.venv/`).
    Python,
    /// Cargo (`Cargo.lock`). Part of the key only; registry sources are not indexed.
    Rust,
}

impl Ecosystem {
    /// Every ecosystem, in key order.
    pub const ALL: [Self; 4] = [Self::Php, Self::Node, Self::Python, Self::Rust];

    /// Stable tag stored in `dep_meta.ecosystem` and in symbol ids.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Php => "php",
            Self::Node => "node",
            Self::Python => "python",
            Self::Rust => "rust",
        }
    }

    /// Lockfile names of this ecosystem, in key order.
    pub fn lockfiles(self) -> &'static [&'static str] {
        match self {
            Self::Php => &["composer.lock"],
            Self::Node => &["package-lock.json", "pnpm-lock.yaml", "yarn.lock"],
            Self::Python => &["poetry.lock", "uv.lock", "requirements.txt"],
            Self::Rust => &["Cargo.lock"],
        }
    }
}

/// One present lockfile: its ecosystem, file name and SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Lockfile {
    pub ecosystem: Ecosystem,
    pub file: String,
    pub sha256: String,
}

/// The cache key of one repository's dependency set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LockfileKey {
    /// SHA-256 over [`DEP_INDEX_FORMAT`] and every `(ecosystem, file, sha256)` triple.
    pub hash: String,
    pub lockfiles: Vec<Lockfile>,
}

impl LockfileKey {
    /// Ecosystems with at least one present lockfile (sorted, distinct).
    pub fn ecosystems(&self) -> Vec<Ecosystem> {
        let set: BTreeSet<Ecosystem> = self.lockfiles.iter().map(|l| l.ecosystem).collect();
        set.into_iter().collect()
    }

    /// Cache database file name: `deps-<first 16 hex digits of the key>.sace-deps.db`.
    pub fn db_file_name(&self) -> String {
        let prefix: String = self.hash.chars().take(16).collect();
        format!("deps-{prefix}.sace-deps.db")
    }
}

/// Compute the lockfile cache key of `repo_root`. `None` when no known lockfile is present.
pub fn lockfile_key(repo_root: &Path) -> Result<Option<LockfileKey>, DepIndexError> {
    let mut lockfiles = Vec::new();
    for eco in Ecosystem::ALL {
        for name in eco.lockfiles() {
            let path = repo_root.join(name);
            if !path.is_file() {
                continue;
            }
            let bytes = fs::read(&path).map_err(|e| io_error(&e))?;
            lockfiles.push(Lockfile {
                ecosystem: eco,
                file: (*name).to_string(),
                sha256: sace_model::sha256_hex(&bytes),
            });
        }
    }
    if lockfiles.is_empty() {
        return Ok(None);
    }
    let mut material = format!("sace-deps-v{DEP_INDEX_FORMAT}\n");
    for l in &lockfiles {
        let _ = writeln!(material, "{}:{}:{}", l.ecosystem.tag(), l.file, l.sha256);
    }
    Ok(Some(LockfileKey {
        hash: sace_model::sha256_hex(material.as_bytes()),
        lockfiles,
    }))
}

/// Walk and size bounds of one index build (per ecosystem).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepLimits {
    /// Maximum source files parsed per ecosystem.
    pub max_files: usize,
    /// Files larger than this are skipped.
    pub max_file_bytes: u64,
    /// Maximum source bytes read per ecosystem.
    pub max_total_bytes: u64,
    /// Longer symbol bodies are truncated (on a char boundary) to this many bytes.
    pub max_body_bytes: usize,
    /// Maximum directory depth below an ecosystem root.
    pub max_depth: usize,
}

impl Default for DepLimits {
    fn default() -> Self {
        Self {
            max_files: 20_000,
            max_file_bytes: 512 * 1024,
            max_total_bytes: 128 * 1024 * 1024,
            max_body_bytes: 64 * 1024,
            max_depth: 32,
        }
    }
}

/// One indexed dependency symbol (a row of `dep_symbols`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DepSymbol {
    pub symbol_id: String,
    /// Ecosystem package (`laravel/framework`, `@types/demo`, `requests`).
    pub package: String,
    /// Repo-relative source path (`vendor/laravel/framework/src/Eloquent/Model.php`).
    pub path: String,
    pub language: String,
    pub kind: String,
    pub display_name: String,
    pub namespace: String,
    /// Normalized declaration signature.
    pub contract: String,
    pub doc: String,
    /// Exact source text of the declaration (possibly truncated, see [`DepLimits`]).
    pub body: String,
}

/// One `dep_meta` row: per ecosystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DepMeta {
    pub lockfile_hash: String,
    pub ecosystem: String,
    pub indexed_at_seq: u64,
    pub symbol_count: u64,
}

/// Search mode of [`DepIndex::search`] (mirrors `search_symbols`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepSearchMode {
    /// Case-insensitive display-name substring.
    Exact,
    /// FTS5 BM25 over identifier-split names, paths, contracts and docs.
    Semantic,
    /// Exact and semantic fused by Reciprocal Rank Fusion.
    Hybrid,
}

/// Filters of [`DepIndex::search`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DepFilter {
    /// Only symbols whose `path` starts with this.
    pub path_prefix: Option<String>,
    pub kind: Option<String>,
    pub limit: usize,
}

/// One search hit with its score (semantic / hybrid only).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DepHit {
    pub symbol: DepSymbol,
    pub score: Option<f64>,
}

/// An open, read-only dependency index.
#[derive(Debug)]
pub struct DepIndex {
    conn: Connection,
    path: PathBuf,
    key: LockfileKey,
    cache_hit: bool,
}

impl DepIndex {
    /// Open the cached index of `repo_root`'s current lockfiles in `cache_dir`, building it
    /// first on a cache miss (`indexed_at_seq` is recorded in `dep_meta`). `None` when the repo
    /// has no known lockfile.
    pub fn open_or_build(
        repo_root: &Path,
        cache_dir: &Path,
        limits: &DepLimits,
        indexed_at_seq: u64,
    ) -> Result<Option<Self>, DepIndexError> {
        let Some(key) = lockfile_key(repo_root)? else {
            return Ok(None);
        };
        Self::open_or_build_keyed(repo_root, cache_dir, key, limits, indexed_at_seq).map(Some)
    }

    /// [`Self::open_or_build`] for an already computed `key`.
    pub fn open_or_build_keyed(
        repo_root: &Path,
        cache_dir: &Path,
        key: LockfileKey,
        limits: &DepLimits,
        indexed_at_seq: u64,
    ) -> Result<Self, DepIndexError> {
        let path = cache_dir.join(key.db_file_name());
        if path.is_file()
            && let Ok(conn) = open_read_only(&path)
            && cache_matches(&conn, &key)
        {
            return Ok(Self {
                conn,
                path,
                key,
                cache_hit: true,
            });
        }
        fs::create_dir_all(cache_dir).map_err(|e| io_error(&e))?;
        let symbols = collect_symbols(repo_root, &key, limits);
        let tmp = cache_dir.join(format!("{}.tmp-{}", key.db_file_name(), std::process::id()));
        if tmp.exists() {
            fs::remove_file(&tmp).map_err(|e| io_error(&e))?;
        }
        if let Err(e) = write_index_db(&tmp, &key, &symbols, indexed_at_seq) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        fs::rename(&tmp, &path).map_err(|e| io_error(&e))?;
        let conn = open_read_only(&path)?;
        Ok(Self {
            conn,
            path,
            key,
            cache_hit: false,
        })
    }

    /// Whether this handle reused an existing cache file (no re-indexing happened).
    pub fn cache_hit(&self) -> bool {
        self.cache_hit
    }

    /// The cache database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn key(&self) -> &LockfileKey {
        &self.key
    }

    /// The `dep_meta` rows (one per ecosystem with a lockfile).
    pub fn meta(&self) -> Result<Vec<DepMeta>, DepIndexError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT lockfile_hash, ecosystem, indexed_at_seq, symbol_count FROM dep_meta \
             ORDER BY ecosystem",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DepMeta {
                lockfile_hash: r.get(0)?,
                ecosystem: r.get(1)?,
                indexed_at_seq: r.get::<_, i64>(2)?.try_into().unwrap_or(0),
                symbol_count: r.get::<_, i64>(3)?.try_into().unwrap_or(0),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Total number of indexed symbols.
    pub fn symbol_count(&self) -> Result<u64, DepIndexError> {
        let n: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM dep_symbols", [], |r| r.get(0))?;
        Ok(n.try_into().unwrap_or(0))
    }

    /// One symbol by id.
    pub fn get(&self, symbol_id: &str) -> Result<Option<DepSymbol>, DepIndexError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {SYMBOL_COLUMNS} FROM dep_symbols WHERE symbol_id = ?1"
        ))?;
        Ok(stmt.query_row(params![symbol_id], row_symbol).optional()?)
    }

    /// Search the index (see [`DepSearchMode`]); at most `filter.limit` hits, best first.
    ///
    /// Every mode ranks display-name matches first ([`name_tier`]): the exact name (same case,
    /// then ignoring case; always surfaced, even when BM25 would not retrieve it), then names
    /// starting with the query, then the mode's own order. Searching `ZodError` thus ranks
    /// `ZodError` ahead of `isZodError` / `formatZodError` / `applyZodErrorsToEvent`.
    pub fn search(
        &self,
        query: &str,
        mode: DepSearchMode,
        filter: &DepFilter,
    ) -> Result<Vec<DepHit>, DepIndexError> {
        if filter.limit == 0 {
            return Ok(Vec::new());
        }
        let hits = match mode {
            DepSearchMode::Exact => self
                .search_exact(query, filter)?
                .into_iter()
                .map(|symbol| DepHit {
                    symbol,
                    score: None,
                })
                .collect(),
            DepSearchMode::Semantic => self.search_bm25(query, filter)?,
            DepSearchMode::Hybrid => {
                let exact = self.search_exact(query, filter)?;
                let semantic = self.search_bm25(query, filter)?;
                let exact_ids: Vec<String> = exact.iter().map(|s| s.symbol_id.clone()).collect();
                let sem_ids: Vec<String> = semantic
                    .iter()
                    .map(|h| h.symbol.symbol_id.clone())
                    .collect();
                let mut pool: BTreeMap<String, DepSymbol> = BTreeMap::new();
                pool.extend(exact.into_iter().map(|s| (s.symbol_id.clone(), s)));
                pool.extend(
                    semantic
                        .into_iter()
                        .map(|h| (h.symbol.symbol_id.clone(), h.symbol)),
                );
                reciprocal_rank_fusion(&[exact_ids, sem_ids])
                    .into_iter()
                    .take(filter.limit)
                    .filter_map(|(id, score)| {
                        pool.remove(&id).map(|symbol| DepHit {
                            symbol,
                            score: Some(score),
                        })
                    })
                    .collect()
            }
        };
        let exact_names = self.search_exact_names(query, filter)?;
        Ok(rank_name_tiers(query, exact_names, hits, filter.limit))
    }

    /// Symbols named exactly `query` (ignoring case), the same-case spelling first.
    fn search_exact_names(
        &self,
        query: &str,
        filter: &DepFilter,
    ) -> Result<Vec<DepSymbol>, DepIndexError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let mut sql =
            format!("SELECT {SYMBOL_COLUMNS} FROM dep_symbols WHERE lower(display_name) = ?1");
        let mut args: Vec<rusqlite::types::Value> =
            vec![query.to_lowercase().into(), query.to_string().into()];
        push_filters(&mut sql, &mut args, filter, "");
        args.push(sql_limit(filter.limit).into());
        let _ = write!(
            sql,
            " ORDER BY display_name = ?2 DESC, display_name, symbol_id LIMIT ?{}",
            args.len()
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), row_symbol)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Case-insensitive display-name substring hits: names starting with the query first, then
    /// shortest name, then name and id.
    fn search_exact(
        &self,
        query: &str,
        filter: &DepFilter,
    ) -> Result<Vec<DepSymbol>, DepIndexError> {
        let needle = query.trim().to_lowercase();
        let mut sql = format!(
            "SELECT {SYMBOL_COLUMNS} FROM dep_symbols WHERE instr(lower(display_name), ?1) > 0"
        );
        let mut args: Vec<rusqlite::types::Value> = vec![needle.into()];
        push_filters(&mut sql, &mut args, filter, "");
        args.push(sql_limit(filter.limit).into());
        let _ = write!(
            sql,
            " ORDER BY substr(lower(display_name), 1, length(?1)) = ?1 DESC, \
             length(display_name), display_name, symbol_id LIMIT ?{}",
            args.len()
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), row_symbol)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// FTS5 `bm25()` hits ("higher is better" scores), ties broken by symbol id.
    fn search_bm25(&self, query: &str, filter: &DepFilter) -> Result<Vec<DepHit>, DepIndexError> {
        let Some(match_q) = fts5_match_query(query) else {
            return Ok(Vec::new());
        };
        let [w_name, w_path, w_contract, w_doc] = BM25_WEIGHTS;
        let mut sql = format!(
            "SELECT {}, bm25(dep_symbols_fts, {w_name:.1}, {w_path:.1}, {w_contract:.1}, {w_doc:.1}) \
             AS score FROM dep_symbols_fts JOIN dep_symbols s ON s.rowid = dep_symbols_fts.rowid \
             WHERE dep_symbols_fts MATCH ?1",
            prefixed_columns("s.")
        );
        let mut args: Vec<rusqlite::types::Value> = vec![match_q.into()];
        push_filters(&mut sql, &mut args, filter, "s.");
        args.push(sql_limit(filter.limit).into());
        let _ = write!(
            sql,
            " ORDER BY score ASC, s.symbol_id ASC LIMIT ?{}",
            args.len()
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
            let symbol = row_symbol(r)?;
            let score: f64 = r.get(10)?;
            // FTS5 `bm25()` is "lower is better"; expose "higher is better".
            Ok(DepHit {
                symbol,
                score: Some(-score),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

/// Display-name match tier of `name` for `query` (lower is better): 0 the exact name, 1 the
/// exact name ignoring case, 2 a name starting with the query (ignoring case), 3 anything else.
fn name_tier(name: &str, query: &str) -> u8 {
    let query = query.trim();
    if query.is_empty() {
        return 3;
    }
    if name == query {
        return 0;
    }
    let name = name.to_lowercase();
    let query = query.to_lowercase();
    if name == query {
        1
    } else if name.starts_with(&query) {
        2
    } else {
        3
    }
}

/// `hits` plus every `exact_names` symbol they miss, stably re-ranked by [`name_tier`] (the
/// mode's own order within a tier), at most `limit`. A scored mode's added exact names carry
/// the best score of `hits`.
fn rank_name_tiers(
    query: &str,
    exact_names: Vec<DepSymbol>,
    mut hits: Vec<DepHit>,
    limit: usize,
) -> Vec<DepHit> {
    let best = hits.iter().filter_map(|h| h.score).reduce(f64::max);
    let scored = hits.iter().any(|h| h.score.is_some());
    let have: BTreeSet<String> = hits.iter().map(|h| h.symbol.symbol_id.clone()).collect();
    let missing = exact_names
        .into_iter()
        .filter(|s| !have.contains(&s.symbol_id))
        .map(|symbol| DepHit {
            symbol,
            score: scored.then(|| best.unwrap_or_default()),
        });
    let mut out: Vec<DepHit> = missing.collect();
    out.append(&mut hits);
    out.sort_by_key(|h| name_tier(&h.symbol.display_name, query));
    out.truncate(limit);
    out
}

/// `dep_symbols` columns in [`row_symbol`] order.
const SYMBOL_COLUMNS: &str =
    "symbol_id, package, path, language, kind, display_name, namespace, contract, doc, body";

/// [`SYMBOL_COLUMNS`] with every column qualified by `prefix` (e.g. `s.`).
fn prefixed_columns(prefix: &str) -> String {
    SYMBOL_COLUMNS
        .split(", ")
        .map(|c| format!("{prefix}{c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Append the `path_prefix` / `kind` filters of `filter` as bound parameters.
fn push_filters(
    sql: &mut String,
    args: &mut Vec<rusqlite::types::Value>,
    filter: &DepFilter,
    qualifier: &str,
) {
    if let Some(prefix) = filter.path_prefix.as_deref().filter(|p| !p.is_empty()) {
        args.push(prefix.to_string().into());
        let n = args.len();
        // `substr`, never `LIKE`: `_` and `%` are LIKE wildcards.
        let _ = write!(sql, " AND substr({qualifier}path, 1, length(?{n})) = ?{n}");
    }
    if let Some(kind) = filter.kind.as_deref() {
        args.push(kind.to_string().into());
        let _ = write!(sql, " AND {qualifier}kind = ?{}", args.len());
    }
}

/// `usize` limit as an `SQLite` integer (saturating).
fn sql_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

/// Decode one [`SYMBOL_COLUMNS`] row.
fn row_symbol(r: &rusqlite::Row<'_>) -> rusqlite::Result<DepSymbol> {
    Ok(DepSymbol {
        symbol_id: r.get(0)?,
        package: r.get(1)?,
        path: r.get(2)?,
        language: r.get(3)?,
        kind: r.get(4)?,
        display_name: r.get(5)?,
        namespace: r.get(6)?,
        contract: r.get(7)?,
        doc: r.get(8)?,
        body: r.get(9)?,
    })
}

/// Open `path` with `SQLITE_OPEN_READ_ONLY`: every write through this handle fails.
fn open_read_only(path: &Path) -> Result<Connection, DepIndexError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.execute_batch("PRAGMA query_only = 1;")?;
    Ok(conn)
}

/// Whether the opened cache was built for exactly `key` (one meta row per keyed ecosystem).
fn cache_matches(conn: &Connection, key: &LockfileKey) -> bool {
    let rows: Result<Vec<(String, String)>, rusqlite::Error> = conn
        .prepare("SELECT lockfile_hash, ecosystem FROM dep_meta ORDER BY ecosystem")
        .and_then(|mut stmt| {
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        });
    let Ok(rows) = rows else {
        return false;
    };
    let want: BTreeSet<&str> = key.ecosystems().into_iter().map(Ecosystem::tag).collect();
    let have: BTreeSet<&str> = rows.iter().map(|(_, eco)| eco.as_str()).collect();
    !rows.is_empty() && rows.iter().all(|(hash, _)| *hash == key.hash) && want == have
}

/// Write a fresh index database at `path` (a temp file the caller renames into place).
fn write_index_db(
    path: &Path,
    key: &LockfileKey,
    symbols: &BTreeMap<Ecosystem, Vec<DepSymbol>>,
    indexed_at_seq: u64,
) -> Result<(), DepIndexError> {
    let mut conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = OFF;
         PRAGMA synchronous = OFF;
         CREATE TABLE dep_meta (
             ecosystem      TEXT PRIMARY KEY,
             lockfile_hash  TEXT NOT NULL,
             indexed_at_seq INTEGER NOT NULL,
             symbol_count   INTEGER NOT NULL
         );
         CREATE TABLE dep_symbols (
             symbol_id    TEXT PRIMARY KEY,
             package      TEXT NOT NULL,
             path         TEXT NOT NULL,
             language     TEXT NOT NULL,
             kind         TEXT NOT NULL,
             display_name TEXT NOT NULL,
             namespace    TEXT NOT NULL,
             contract     TEXT NOT NULL,
             doc          TEXT NOT NULL,
             body         TEXT NOT NULL
         );
         CREATE INDEX dep_symbols_path ON dep_symbols(path);
         CREATE VIRTUAL TABLE dep_symbols_fts USING fts5(
             name_tokens,
             path_tokens,
             contract_tokens,
             doc_tokens,
             tokenize = 'porter unicode61'
         );",
    )?;
    let tx = conn.transaction()?;
    let seq = i64::try_from(indexed_at_seq).unwrap_or(i64::MAX);
    for eco in key.ecosystems() {
        let list = symbols.get(&eco).map_or(&[][..], Vec::as_slice);
        for s in list {
            tx.execute(
                "INSERT INTO dep_symbols (symbol_id, package, path, language, kind, display_name, \
                 namespace, contract, doc, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    s.symbol_id,
                    s.package,
                    s.path,
                    s.language,
                    s.kind,
                    s.display_name,
                    s.namespace,
                    s.contract,
                    s.doc,
                    s.body
                ],
            )?;
            let rowid = tx.last_insert_rowid();
            let name = format!(
                "{} {}",
                name_tokens(&s.display_name),
                path_tokens(&s.package)
            );
            tx.execute(
                "INSERT INTO dep_symbols_fts (rowid, name_tokens, path_tokens, contract_tokens, \
                 doc_tokens) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    rowid,
                    name,
                    path_tokens(&s.path),
                    contract_tokens(&s.contract),
                    doc_tokens(&s.doc)
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO dep_meta (ecosystem, lockfile_hash, indexed_at_seq, symbol_count) \
             VALUES (?1, ?2, ?3, ?4)",
            params![
                eco.tag(),
                key.hash,
                seq,
                i64::try_from(list.len()).unwrap_or(i64::MAX)
            ],
        )?;
    }
    tx.commit()?;
    conn.close().map_err(|(_, e)| DepIndexError::from(e))?;
    Ok(())
}
