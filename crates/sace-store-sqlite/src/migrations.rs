//! Deterministic, transactional `SQLite` `PRAGMA user_version` forward-migration runner and
//! read-only schema invariant verification for [`crate::SqliteStore`].
//!
//! Every schema transition executes inside its own `BEGIN IMMEDIATE ... COMMIT` transaction and
//! updates `PRAGMA user_version` atomically inside that same transaction. Databases created by a
//! newer SACE binary (`user_version > CURRENT_SCHEMA_VERSION`) or with a negative header version
//! are rejected fail-closed before any WAL switch, DDL, or write transaction touches the file.

use crate::durable_tx;
use crate::schema::{CORE_STORE_DDL, HEAD_INDEX_DDL, INITIAL_IMPORT_INDEXES};
use crate::{SqliteStore, backend, check_legacy_projection, check_schema_version};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use sace_engine::StoreError;
use std::collections::BTreeSet;
use std::fmt;

/// Current `SQLite` `PRAGMA user_version` for the main SACE repository store
/// ([`crate::SqliteStore`]).
///
/// Governs the repository store only; the separate external dependency cache
/// ([`crate::dep_index`]) versions its own cache files via [`crate::dep_index::DEP_INDEX_FORMAT`].
///
/// - `0`: fresh or legacy pre-versioning databases.
/// - `1`: baseline schema (may still lack `tx_test_gates.tested_scope` or contain legacy
///   pre-`member_slots` projection markers).
/// - `2`: symbol bodies verified free of legacy pre-`member_slots` projection markers,
///   `tx_test_gates.tested_scope` present, and all additive tables/indexes materialized.
/// - `> CURRENT_SCHEMA_VERSION`: created by a newer version of SACE; refused fail-closed without
///   mutating the database.
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

/// One deterministic forward migration step (`from_version -> to_version`).
///
/// Each step executes inside a single `BEGIN IMMEDIATE ... COMMIT` transaction that also updates
/// `PRAGMA user_version = to_version` atomically before committing.
#[derive(Clone, Copy)]
pub struct Migration {
    /// Expected `PRAGMA user_version` immediately before this step runs.
    pub from_version: u32,
    /// `PRAGMA user_version` stamped atomically when this step commits.
    pub to_version: u32,
    /// Stable, unique step name for diagnostics and reports.
    pub name: &'static str,
    pub(crate) apply: fn(&Transaction<'_>) -> Result<(), StoreError>,
}

impl fmt::Debug for Migration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Migration")
            .field("from_version", &self.from_version)
            .field("to_version", &self.to_version)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Summary returned by the migration runner when opening or upgrading a database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    /// `PRAGMA user_version` observed before running migrations.
    pub initial_version: u32,
    /// `PRAGMA user_version` after the runner completed.
    pub final_version: u32,
    /// Ordered names of migration steps actually applied during this open.
    pub applied_steps: Vec<&'static str>,
    /// True if an already-current database was missing additive tables/indexes/columns and was
    /// repaired transactionally.
    pub repaired_additive_schema: bool,
}

/// Summary returned by read-only schema invariant verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaInvariantReport {
    /// Validated `PRAGMA user_version`.
    pub user_version: u32,
    /// Number of required tables verified present in `sqlite_schema`.
    pub required_tables_checked: usize,
    /// Number of required indexes verified present in `sqlite_schema`.
    pub required_indexes_checked: usize,
    /// Number of required version-specific columns verified via `pragma_table_info`.
    pub required_columns_checked: usize,
}

/// Required tables (including FTS5 virtual tables) at [`CURRENT_SCHEMA_VERSION`].
const REQUIRED_TABLES_V2: &[&str] = &[
    "symbol_blobs",
    "container_blobs",
    "snapshots",
    "snapshot_symbols",
    "snapshot_containers",
    "snapshot_sym_deltas",
    "snapshot_ctr_deltas",
    "initial_caller_directives",
    "head_refs_synced",
    "head_symbols",
    "head_containers",
    "head_edges",
    "head_symbols_fts",
    "head_bodies_fts_synced",
    "head_bodies_fts_ids",
    "head_bodies_fts",
    "head_search_fts_synced",
    "head_search_fts_ids",
    "head_search_fts",
    "head_unresolved_edges",
    "head_overlays",
    "head_overlay_masks",
    "commits",
    "refs",
    "git_commits",
    "git_ref_cursors",
    "git_checkout_provenance",
    "export_receipts",
    "tx_test_gates",
    "test_result_cache",
    "gc_pins",
    "active_txs",
    "idempotency_keys",
    "sgp_tx_seq",
    "sgp_txs",
    "source_revisions",
    "source_chunks",
    "source_blobs",
    "source_blob_chunks",
    "source_entries",
    "incremental_semantics_roots",
    "incremental_semantics_entries",
];

/// Required explicit secondary indexes at [`CURRENT_SCHEMA_VERSION`].
const REQUIRED_INDEXES_V2: &[&str] = &[
    "idx_ssd_ctr",
    "idx_scd_path",
    "idx_hsfi_ctr",
    "idx_ho_snap",
    "idx_ho_base",
    "idx_gc_pins_snap",
    "idx_ss_ctr",
    "idx_sc_path",
    "idx_hs_ctr",
    "idx_hs_scope",
    "idx_hs_name",
    "idx_hs_dot_name",
    "idx_hs_scope_name",
    "idx_hc_path",
    "idx_he_rev",
    "idx_active_txs_lease",
    "idx_active_txs_agent",
    "idx_idempotency_created",
    "idx_sgp_txs_state",
    "idx_test_result_cache_lru",
];

/// Required versioned columns `(table_name, column_name)` at [`CURRENT_SCHEMA_VERSION`].
const REQUIRED_COLUMNS_V2: &[(&str, &str)] = &[
    ("snapshot_symbols", "namespace"),
    ("snapshot_sym_deltas", "namespace"),
    ("tx_test_gates", "tested_scope"),
    ("incremental_semantics_entries", "encoding"),
];

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, StoreError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        rusqlite::params![table, column],
        |row| row.get(0),
    )
    .map_err(backend)
}

// @sace-calls init_schema
fn apply_baseline_schema_in_tx(tx: &Transaction<'_>) -> Result<(), StoreError> {
    tx.execute_batch(CORE_STORE_DDL)
        .map_err(|e| StoreError::SnapshotNotFound(format!("sqlite schema init failed: {e}")))?;
    tx.execute_batch(HEAD_INDEX_DDL)
        .map_err(|e| StoreError::SnapshotNotFound(format!("sqlite schema init failed: {e}")))?;
    tx.execute_batch(INITIAL_IMPORT_INDEXES).map_err(backend)?;
    durable_tx::init_schema(tx)?;
    Ok(())
}

fn apply_v2_additive_schema_in_tx(tx: &Transaction<'_>) -> Result<(), StoreError> {
    apply_baseline_schema_in_tx(tx)?;
    for ddl in crate::object_store::QUALIFIED_NAME_INDEXES {
        tx.execute_batch(ddl).map_err(backend)?;
    }
    tx.execute_batch(crate::source_inventory::DDL)
        .map_err(backend)?;
    tx.execute_batch(crate::incremental_semantics::DDL)
        .map_err(backend)?;
    if !table_has_column(tx, "incremental_semantics_entries", "encoding")? {
        tx.execute_batch(
            "ALTER TABLE incremental_semantics_entries ADD COLUMN encoding
             INTEGER NOT NULL DEFAULT 0 CHECK(encoding IN (0, 1))",
        )
        .map_err(backend)?;
    }
    if !table_has_column(tx, "tx_test_gates", "tested_scope")? {
        tx.execute_batch("ALTER TABLE tx_test_gates ADD COLUMN tested_scope TEXT")
            .map_err(backend)?;
    }
    Ok(())
}

/// `v0 -> v1`: materialize baseline store tables, secondary indexes, and durable tx tables.
/// Uses `IF NOT EXISTS` throughout so pre-versioning (`v0`) databases keep 100% of existing rows.
fn migrate_v0_to_v1(tx: &Transaction<'_>) -> Result<(), StoreError> {
    apply_baseline_schema_in_tx(tx)
}

/// `v1 -> v2`: ensure all additive `v2` tables/indexes exist, add `tx_test_gates.tested_scope` if
/// absent, and re-verify that no legacy pre-`member_slots` projection markers exist in
/// `symbol_blobs`.
fn migrate_v1_to_v2(tx: &Transaction<'_>) -> Result<(), StoreError> {
    apply_v2_additive_schema_in_tx(tx)?;
    check_legacy_projection(tx)?;
    Ok(())
}

/// Ordered forward-migration registry from `v0` through [`CURRENT_SCHEMA_VERSION`].
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        from_version: 0,
        to_version: 1,
        name: "v0_to_v1_baseline_schema",
        apply: migrate_v0_to_v1,
    },
    Migration {
        from_version: 1,
        to_version: 2,
        name: "v1_to_v2_member_slots_and_scoped_test_gates",
        apply: migrate_v1_to_v2,
    },
];

/// Validate that `migrations` forms a contiguous, strictly forward chain from `v0` to
/// `target_version` with unique, non-empty step names.
pub fn validate_migrations_table(
    migrations: &[Migration],
    target_version: u32,
) -> Result<(), StoreError> {
    if target_version == 0 {
        if migrations.is_empty() {
            return Ok(());
        }
        return Err(StoreError::Backend(
            "migration table must be empty when target schema version is 0".into(),
        ));
    }
    if migrations.is_empty() {
        return Err(StoreError::Backend(format!(
            "migration table is empty but target schema version is v{target_version}"
        )));
    }

    let mut expected_from: u32 = 0;
    let mut seen_names = BTreeSet::new();
    for step in migrations {
        if step.name.trim().is_empty() {
            return Err(StoreError::Backend(format!(
                "migration step v{} -> v{} has an empty name",
                step.from_version, step.to_version
            )));
        }
        if !seen_names.insert(step.name) {
            return Err(StoreError::Backend(format!(
                "duplicate migration step name '{}'",
                step.name
            )));
        }
        if step.from_version != expected_from {
            return Err(StoreError::Backend(format!(
                "migration '{}' starts at v{}, expected contiguous v{expected_from}",
                step.name, step.from_version
            )));
        }
        let expected_to = step.from_version.checked_add(1).ok_or_else(|| {
            StoreError::Backend(format!("migration '{}' overflows u32 version", step.name))
        })?;
        if step.to_version != expected_to {
            return Err(StoreError::Backend(format!(
                "migration '{}' targets v{}, expected strictly forward v{expected_to}",
                step.name, step.to_version
            )));
        }
        expected_from = step.to_version;
    }

    if expected_from != target_version {
        return Err(StoreError::Backend(format!(
            "migration table ends at v{expected_from}, expected target schema v{target_version}"
        )));
    }
    Ok(())
}

/// Read `PRAGMA user_version` without mutating the database, rejecting negative or future
/// versions.
pub(crate) fn read_validated_user_version(
    conn: &Connection,
    max_supported: u32,
) -> Result<u32, StoreError> {
    let raw: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(backend)?;
    if raw < 0 {
        return Err(StoreError::Backend(format!(
            "invalid SACE database schema version {raw} (this binary supports up to v{max_supported}); database header may be corrupted"
        )));
    }
    if raw > i64::from(max_supported) {
        return Err(StoreError::Backend(format!(
            "database was created by a newer version of SACE (schema v{raw}, this binary supports up to v{max_supported}); upgrade SACE to open this database"
        )));
    }
    u32::try_from(raw).map_err(backend)
}

/// Configure connection pragmas without writing to an already-WAL or `:memory:` database.
fn configure_connection_pragmas(conn: &Connection) -> Result<(), StoreError> {
    for attempt in 0_u32..32 {
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map_err(backend)?;
        if journal_mode.eq_ignore_ascii_case("wal") || journal_mode.eq_ignore_ascii_case("memory") {
            break;
        }
        match conn.execute_batch("PRAGMA journal_mode = WAL;") {
            Ok(()) => break,
            Err(rusqlite::Error::SqliteFailure(err, _))
                if matches!(
                    err.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) && attempt + 1 < 32 =>
            {
                std::thread::sleep(std::time::Duration::from_millis(u64::from(attempt + 1) * 5));
            }
            Err(err) => return Err(backend(err)),
        }
    }
    conn.execute_batch(
        r"
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA cache_size = -16384;
        PRAGMA mmap_size = 67108864;
        PRAGMA temp_store = MEMORY;
        ",
    )
    .map_err(backend)
}

/// Read-only verification that an open database satisfies every [`CURRENT_SCHEMA_VERSION`]
/// structural invariant (version stamp, required tables, required indexes, versioned columns, and
/// durable sequence seed row).
pub(crate) fn verify_schema_invariants(
    conn: &Connection,
) -> Result<SchemaInvariantReport, StoreError> {
    let user_version = read_validated_user_version(conn, CURRENT_SCHEMA_VERSION)?;
    if user_version != CURRENT_SCHEMA_VERSION {
        return Err(StoreError::Backend(format!(
            "schema invariant check expected v{CURRENT_SCHEMA_VERSION}, found v{user_version}"
        )));
    }

    let mut tables = BTreeSet::new();
    let mut indexes = BTreeSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT type, name FROM sqlite_schema WHERE type IN ('table', 'index')")
            .map_err(backend)?;
        let mut rows = stmt.query([]).map_err(backend)?;
        while let Some(row) = rows.next().map_err(backend)? {
            let obj_type: String = row.get(0).map_err(backend)?;
            let name: String = row.get(1).map_err(backend)?;
            match obj_type.as_str() {
                "table" => {
                    tables.insert(name);
                }
                "index" => {
                    indexes.insert(name);
                }
                _ => {}
            }
        }
    }

    for &table in REQUIRED_TABLES_V2 {
        if !tables.contains(table) {
            return Err(StoreError::Backend(format!(
                "schema invariant violation (v{CURRENT_SCHEMA_VERSION}): missing required table '{table}'"
            )));
        }
    }

    for &index in REQUIRED_INDEXES_V2 {
        if !indexes.contains(index) {
            return Err(StoreError::Backend(format!(
                "schema invariant violation (v{CURRENT_SCHEMA_VERSION}): missing required index '{index}'"
            )));
        }
    }

    for &(table, column) in REQUIRED_COLUMNS_V2 {
        if !table_has_column(conn, table, column)? {
            return Err(StoreError::Backend(format!(
                "schema invariant violation (v{CURRENT_SCHEMA_VERSION}): table '{table}' is missing required column '{column}'"
            )));
        }
    }

    let has_seq_row: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sgp_tx_seq WHERE id = 1)",
            [],
            |row| row.get(0),
        )
        .map_err(backend)?;
    if !has_seq_row {
        return Err(StoreError::Backend(format!(
            "schema invariant violation (v{CURRENT_SCHEMA_VERSION}): table 'sgp_tx_seq' is missing seed row (id = 1)"
        )));
    }

    Ok(SchemaInvariantReport {
        user_version,
        required_tables_checked: REQUIRED_TABLES_V2.len(),
        required_indexes_checked: REQUIRED_INDEXES_V2.len(),
        required_columns_checked: REQUIRED_COLUMNS_V2.len(),
    })
}

/// Execute ordered forward migrations from the database's current `PRAGMA user_version` up to
/// `target_version`.
///
/// - Rejects `user_version < 0` and `user_version > target_version` fail-closed before any write.
/// - Performs zero writes when `user_version == target_version`.
/// - Wraps each migration step and its `PRAGMA user_version = to_version` update in one atomic
///   `BEGIN IMMEDIATE ... COMMIT` transaction, re-checking `PRAGMA user_version` after acquiring
///   the write lock so concurrent openers never double-apply a step.
// @sace-calls migrate_v0_to_v1
// @sace-calls migrate_v1_to_v2
pub(crate) fn run_migrations_with(
    conn: &mut Connection,
    migrations: &[Migration],
    target_version: u32,
) -> Result<MigrationReport, StoreError> {
    validate_migrations_table(migrations, target_version)?;

    let initial_version = read_validated_user_version(conn, target_version)?;
    if initial_version == target_version {
        return Ok(MigrationReport {
            initial_version,
            final_version: initial_version,
            applied_steps: Vec::new(),
            repaired_additive_schema: false,
        });
    }

    let mut applied_steps = Vec::new();
    let mut current = initial_version;

    for step in migrations {
        if step.from_version < current {
            continue;
        }
        if step.from_version != current {
            return Err(StoreError::Backend(format!(
                "migration chain gap: database is at v{current} but step '{}' expects v{}",
                step.name, step.from_version
            )));
        }

        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let locked_version = read_validated_user_version(&tx, target_version)?;
        if locked_version > step.from_version {
            // A concurrent opener already advanced past this step; release without writing.
            tx.rollback().map_err(backend)?;
            current = locked_version;
            continue;
        }
        if locked_version != step.from_version {
            return Err(StoreError::Backend(format!(
                "unexpected schema version v{locked_version} while preparing migration '{}' (expected v{})",
                step.name, step.from_version
            )));
        }

        (step.apply)(&tx)?;
        tx.pragma_update(None, "user_version", step.to_version)
            .map_err(backend)?;
        tx.commit().map_err(backend)?;

        applied_steps.push(step.name);
        current = step.to_version;
    }

    if current != target_version {
        return Err(StoreError::Backend(format!(
            "migration runner stopped at v{current}, expected v{target_version}"
        )));
    }

    Ok(MigrationReport {
        initial_version,
        final_version: current,
        applied_steps,
        repaired_additive_schema: false,
    })
}

/// Full store-open schema entry point:
/// 1. Fail-closed read-only check (`< 0`, `> CURRENT_SCHEMA_VERSION`, legacy projection markers)
///    before `PRAGMA journal_mode = WAL` or any DDL so unsupported databases are never mutated.
/// 2. Connection pragmas (skips `PRAGMA journal_mode = WAL` if already WAL or `:memory:`).
/// 3. Forward migrations when `user_version < CURRENT_SCHEMA_VERSION`, else zero-write read-only
///    invariant verification (with transactional additive repair only when an older `v2` database
///    lacks additive tables/indexes/columns).
pub(crate) fn ensure_schema_ready(conn: &mut Connection) -> Result<MigrationReport, StoreError> {
    let existing_version = check_schema_version(conn)?;
    configure_connection_pragmas(conn)?;

    if existing_version < CURRENT_SCHEMA_VERSION {
        let report = run_migrations_with(conn, MIGRATIONS, CURRENT_SCHEMA_VERSION)?;
        verify_schema_invariants(conn)?;
        return Ok(report);
    }

    // Fast path for already-current databases: pure read-only verification, zero schema writes.
    if verify_schema_invariants(conn).is_ok() {
        return Ok(MigrationReport {
            initial_version: existing_version,
            final_version: existing_version,
            applied_steps: Vec::new(),
            repaired_additive_schema: false,
        });
    }

    // Additive repair for older v2 databases that predated additive tables (e.g. pre-#77 overlay
    // tables). Runs inside a single atomic `BEGIN IMMEDIATE ... COMMIT` transaction without
    // losing any existing rows.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(backend)?;
    let locked_version = read_validated_user_version(&tx, CURRENT_SCHEMA_VERSION)?;
    if locked_version != CURRENT_SCHEMA_VERSION {
        return Err(StoreError::Backend(format!(
            "schema version changed to v{locked_version} during additive repair (expected v{CURRENT_SCHEMA_VERSION})"
        )));
    }
    apply_v2_additive_schema_in_tx(&tx)?;
    tx.commit().map_err(backend)?;

    verify_schema_invariants(conn)?;
    Ok(MigrationReport {
        initial_version: existing_version,
        final_version: existing_version,
        applied_steps: Vec::new(),
        repaired_additive_schema: true,
    })
}

/// Read-only check whether any pre-#246 `\0sace.git-sync:` recovery rows exist in
/// `git_ref_cursors`. Avoids acquiring a write transaction on healthy opens.
pub(crate) fn has_legacy_git_sync_intents(conn: &Connection) -> Result<bool, StoreError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM git_ref_cursors \
         WHERE substr(CAST(ref_name AS BLOB), 1, 1) = X'00')",
        [],
        |row| row.get(0),
    )
    .map_err(backend)
}

impl SqliteStore {
    /// Read the database's current validated `PRAGMA user_version` without mutating the store.
    pub fn schema_version(&self) -> Result<u32, StoreError> {
        read_validated_user_version(&self.read_conn(), CURRENT_SCHEMA_VERSION)
    }

    /// Run read-only schema invariant verification against the live store.
    pub fn verify_schema_invariants(&self) -> Result<SchemaInvariantReport, StoreError> {
        verify_schema_invariants(&self.read_conn())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CURRENT_SCHEMA_VERSION, Migration, ensure_schema_ready, has_legacy_git_sync_intents,
        read_validated_user_version, run_migrations_with, validate_migrations_table,
        verify_schema_invariants,
    };
    use rusqlite::{Connection, Transaction};
    use sace_engine::StoreError;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn step1_ok(tx: &Transaction<'_>) -> Result<(), StoreError> {
        tx.execute_batch(
            "CREATE TABLE step1_data (id INTEGER PRIMARY KEY, val TEXT NOT NULL);
             INSERT INTO step1_data VALUES (1, 'preserved');",
        )
        .map_err(crate::backend)
    }

    fn step2_fail(tx: &Transaction<'_>) -> Result<(), StoreError> {
        tx.execute_batch("CREATE TABLE partial_step2 (id INTEGER PRIMARY KEY);")
            .map_err(crate::backend)?;
        Err(StoreError::Backend("simulated migration crash".into()))
    }

    #[test]
    fn validate_rejects_malformed_chains() {
        let single = [Migration {
            from_version: 0,
            to_version: 1,
            name: "s1",
            apply: step1_ok,
        }];
        let gap = [
            Migration {
                from_version: 0,
                to_version: 1,
                name: "s1",
                apply: step1_ok,
            },
            Migration {
                from_version: 2,
                to_version: 3,
                name: "s3",
                apply: step1_ok,
            },
        ];
        let dup = [
            Migration {
                from_version: 0,
                to_version: 1,
                name: "dup",
                apply: step1_ok,
            },
            Migration {
                from_version: 1,
                to_version: 2,
                name: "dup",
                apply: step1_ok,
            },
        ];
        let down = [Migration {
            from_version: 0,
            to_version: 0,
            name: "d",
            apply: step1_ok,
        }];
        let blank = [Migration {
            from_version: 0,
            to_version: 1,
            name: " ",
            apply: step1_ok,
        }];
        assert!(validate_migrations_table(&[], 0).is_ok());
        assert!(validate_migrations_table(&[], 1).is_err());
        assert!(validate_migrations_table(&single, 0).is_err());
        assert!(validate_migrations_table(&single, 2).is_err());
        assert!(validate_migrations_table(&gap, 3).is_err());
        assert!(validate_migrations_table(&dup, 2).is_err());
        assert!(validate_migrations_table(&down, 1).is_err());
        assert!(validate_migrations_table(&blank, 1).is_err());
    }

    #[test]
    fn failed_step_rolls_back_ddl_and_user_version_atomically() -> TestResult {
        let mut conn = Connection::open_in_memory()?;
        let chain = [
            Migration {
                from_version: 0,
                to_version: 1,
                name: "v0_v1",
                apply: step1_ok,
            },
            Migration {
                from_version: 1,
                to_version: 2,
                name: "v1_v2_fail",
                apply: step2_fail,
            },
        ];
        let err = run_migrations_with(&mut conn, &chain, 2)
            .err()
            .ok_or("expected simulated migration failure")?;
        assert!(err.to_string().contains("simulated migration crash"));
        assert_eq!(read_validated_user_version(&conn, 2)?, 1);
        let val: String =
            conn.query_row("SELECT val FROM step1_data WHERE id = 1", [], |r| r.get(0))?;
        assert_eq!(val, "preserved");
        let leaked: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'partial_step2')",
            [],
            |r| r.get(0),
        )?;
        assert!(!leaked, "failed migration DDL must roll back");
        Ok(())
    }

    #[test]
    fn ensure_schema_ready_is_zero_write_on_reopen_and_invariants_catch_drift() -> TestResult {
        let mut conn = Connection::open_in_memory()?;
        let first = ensure_schema_ready(&mut conn)?;
        assert_eq!(first.initial_version, 0);
        assert_eq!(first.final_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(first.applied_steps.len(), 2);
        assert!(!first.repaired_additive_schema);
        assert!(!has_legacy_git_sync_intents(&conn)?);

        let cookie_before: i64 = conn.query_row("PRAGMA schema_version", [], |r| r.get(0))?;
        let changes_before = conn.total_changes();
        let second = ensure_schema_ready(&mut conn)?;
        assert!(second.applied_steps.is_empty());
        assert!(!second.repaired_additive_schema);
        assert_eq!(
            conn.query_row::<i64, _, _>("PRAGMA schema_version", [], |r| r.get(0))?,
            cookie_before
        );
        assert_eq!(conn.total_changes(), changes_before);

        conn.execute_batch(
            "DROP INDEX idx_hs_dot_name;
             DROP INDEX idx_hs_scope_name;
             INSERT INTO head_symbols VALUES ('main', 'member', 'version', 'Nested.Type::member',
                                              'value', 'container', 1);",
        )?;
        let repaired = ensure_schema_ready(&mut conn)?;
        assert!(repaired.repaired_additive_schema);
        assert_eq!(repaired.final_version, CURRENT_SCHEMA_VERSION);
        assert_eq!(
            conn.query_row::<String, _, _>("SELECT symbol_id FROM head_symbols", [], |r| r.get(0))?,
            "member"
        );
        assert!(!ensure_schema_ready(&mut conn)?.repaired_additive_schema);

        conn.execute("DELETE FROM sgp_tx_seq", [])?;
        assert!(verify_schema_invariants(&conn).is_err());
        conn.execute("INSERT INTO sgp_tx_seq(id, next_tx_id) VALUES (1, 1)", [])?;
        conn.execute_batch("DROP INDEX idx_gc_pins_snap;")?;
        assert!(verify_schema_invariants(&conn).is_err());
        conn.execute_batch("DROP TABLE export_receipts;")?;
        assert!(verify_schema_invariants(&conn).is_err());
        Ok(())
    }
}
