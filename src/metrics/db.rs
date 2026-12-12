//! Metrics storage for local history and offline buffering.
//!
//! Every metric event is stored here. `delivered_ts IS NULL` means the row is
//! still pending upload; delivered rows are retained as the local history.
//! Server handles idempotency.

use crate::error::GitAiError;
use crate::metrics::attrs::attr_pos;
use crate::metrics::events::{checkpoint_pos, otel_trace_pos, session_event_pos};
use crate::metrics::pos_encoded::sparse_get_string;
use crate::metrics::types::{MetricEvent, MetricEventId};
use rusqlite::types::{Type, ValueRef};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Map, Value};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

/// Current schema version (must match MIGRATIONS.len())
const SCHEMA_VERSION: usize = 5;

// This value is part of the metrics retry index schema. Changing it requires a
// migration that rebuilds `metrics_retryable` with the same literal used by
// the retry queries below; SQLite cannot prove a parameterized predicate
// implies a partial-index predicate.
const MAX_METRIC_UPLOAD_ATTEMPTS: u32 = 6;
const METRIC_PROCESSING_LOCK_TIMEOUT_SECS: u64 = 10 * 60;
pub(crate) const METADATA_BACKFILL_BATCH_SIZE: usize = 1000;
const EVENT_METADATA_BACKFILL_COMPLETED_KEY: &str = "event_metadata_backfill_completed";
const LAST_PRUNE_TS: &str = "metrics_last_prune_ts";
const LATEST_PRUNED_EVENT_TS: &str = "metrics_latest_pruned_event_ts";
const RETENTION_DAYS: &str = "metrics_retention_days";
pub(crate) const DEFAULT_RETENTION_DAYS: u32 = 365;
const NS_PER_SECOND: u128 = 1_000_000_000;

// Share the prepared statement across keys. Each read uses the current SQLite snapshot.
const METADATA_VALUE_SQL: &str = "SELECT value FROM schema_metadata WHERE key = ?1";

const RETRYABLE_METRIC_IDS_SQL: &str = "SELECT id FROM metrics \
     WHERE delivered_ts IS NULL \
       AND processing_started_at IS NULL \
       AND next_retry_at <= ?1 \
       AND attempts < 6 \
     ORDER BY next_retry_at ASC, id DESC \
     LIMIT ?2";

/// Database migrations - each migration upgrades the schema by one version
const MIGRATIONS: &[&str] = &[
    // Migration 0 -> 1: Initial schema with metrics table
    r#"
    CREATE TABLE IF NOT EXISTS metrics (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        event_json TEXT NOT NULL
    );
    "#,
    // Migration 1 -> 2: Persistent rate limiter state for agent_usage events
    r#"
    CREATE TABLE IF NOT EXISTS agent_usage_throttle (
        prompt_id TEXT PRIMARY KEY,
        last_sent_ts INTEGER NOT NULL
    );
    "#,
    // Migration 2 -> 3: Keep delivered metrics and add row-level retry state.
    r#"
    CREATE INDEX IF NOT EXISTS metrics_pending_retry
        ON metrics (delivered_ts, next_retry_at, id)
        WHERE delivered_ts IS NULL;

    CREATE INDEX IF NOT EXISTS metrics_processing_started_at
        ON metrics (processing_started_at)
        WHERE delivered_ts IS NULL AND processing_started_at IS NOT NULL;
    "#,
    // Migration 3 -> 4: Cache event metadata for efficient history/backfill queries.
    r#"
    CREATE INDEX IF NOT EXISTS metrics_event_ts_kind
        ON metrics (event_ts, event_kind, id)
        WHERE event_ts IS NOT NULL AND event_kind IS NOT NULL;

    CREATE INDEX IF NOT EXISTS metrics_session_kind_ts
        ON metrics (session_id, event_kind, event_ts, id)
        WHERE session_id IS NOT NULL
            AND event_kind IS NOT NULL
            AND event_ts IS NOT NULL;

    CREATE INDEX IF NOT EXISTS metrics_parent_session_kind_ts
        ON metrics (parent_session_id, event_kind, event_ts, id)
        WHERE parent_session_id IS NOT NULL
            AND event_kind IS NOT NULL
            AND event_ts IS NOT NULL;
    "#,
    // Migration 4 -> 5: Keep terminal history out of retry lookups. The
    // predicate and ordering intentionally match dequeue/count queries.
    r#"
    CREATE INDEX IF NOT EXISTS metrics_retryable
        ON metrics (next_retry_at ASC, id DESC)
        WHERE delivered_ts IS NULL
            AND processing_started_at IS NULL
            AND attempts < 6;

    DROP INDEX IF EXISTS metrics_pending_retry;
    "#,
];

/// Global database singleton
static METRICS_DB: OnceLock<Mutex<MetricsDatabase>> = OnceLock::new();

/// Record returned from database queries
#[derive(Debug, Clone)]
pub struct MetricRecord {
    pub id: i64,
    pub event_json: String,
    pub attempts: u32,
    pub next_retry_at: u64,
}

/// Record returned for local usage aggregation from the metrics table.
#[derive(Debug, Clone)]
pub struct MetricHistoryRecord {
    pub event_id: u16,
    pub ts: u32,
    pub repo_url: Option<String>,
    pub event: MetricEvent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionEventRecoveryCandidate {
    pub row_id: i64,
    pub event_ts: u32,
    pub session_id: String,
    pub trace_id: Option<String>,
    pub tool: String,
    pub model: Option<String>,
    pub external_session_id: String,
    pub external_tool_use_id: Option<String>,
    pub repo_url: Option<String>,
}

/// Point-in-time status summary for local metric delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetricsStatus {
    pub total: usize,
    pub delivered: usize,
    pub not_delivered: usize,
    pub pending_retryable: usize,
    pub waiting_retry: usize,
    pub processing: usize,
    pub stopped_after_errors: usize,
    pub rows_with_errors: usize,
    pub latest_error: Option<String>,
}

/// Summary returned by event metadata backfill work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetricMetadataBackfillSummary {
    pub scanned: usize,
    pub updated: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MetricEventMetadata {
    event_ts: u32,
    event_kind: u16,
    trace_id: Option<String>,
    session_id: Option<String>,
    parent_session_id: Option<String>,
    tool: Option<String>,
    external_session_id: Option<String>,
    external_parent_session_id: Option<String>,
    external_event_id: Option<String>,
    external_parent_event_id: Option<String>,
    external_tool_use_id: Option<String>,
}

struct PruneCandidates {
    ids: Vec<i64>,
    undated_len: usize,
    cutoff: u64,
    newest: Option<u64>,
}

/// Database wrapper for metrics storage
pub struct MetricsDatabase {
    conn: Connection,
    is_fallback: bool,
}

impl MetricsDatabase {
    /// Default history and offline retry window when the shared setting is absent.
    const METRICS_RETENTION_SECS: u64 = DEFAULT_RETENTION_DAYS as u64 * 86_400;
    /// Minimum interval between prune passes (24 hours).
    const METRICS_PRUNE_INTERVAL_SECS: u64 = 24 * 3600;

    /// Get or initialize the global database
    pub fn global() -> Result<&'static Mutex<MetricsDatabase>, GitAiError> {
        let db_mutex = METRICS_DB.get_or_init(|| match Self::new() {
            Ok(db) => Mutex::new(db),
            Err(e) => {
                eprintln!("[Error] Failed to initialize metrics database: {}", e);
                Mutex::new(
                    Self::new_fallback().expect("Failed to create fallback metrics database"),
                )
            }
        });

        Ok(db_mutex)
    }

    fn from_connection(conn: Connection) -> Self {
        Self {
            conn,
            is_fallback: false,
        }
    }

    /// Create a new database connection
    fn new() -> Result<Self, GitAiError> {
        Self::open_primary(Self::database_path()?)
    }

    fn open_primary(db_path: PathBuf) -> Result<Self, GitAiError> {
        // Ensure parent directory exists
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Without a primary, sidecars may be the only remaining recovery data.
        // With a primary, let SQLite handle its sidecars normally.
        let absent = |path: &std::path::Path| {
            path.symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        };
        let create = absent(&db_path)
            && ["-wal", "-shm", "-journal"].into_iter().all(|suffix| {
                let mut name = db_path.as_os_str().to_owned();
                name.push(suffix);
                absent(std::path::Path::new(&name))
            });
        let mut flags = rusqlite::OpenFlags::default();
        flags.set(rusqlite::OpenFlags::SQLITE_OPEN_CREATE, create);
        let conn = crate::sqlite::open_with_flags_and_memory_limits(&db_path, flags)?;
        Self::initialize_primary(conn, create)
    }

    fn initialize_primary(conn: Connection, create: bool) -> Result<Self, GitAiError> {
        let mut db = Self::from_connection(conn);
        // Only these optional reads are nonblocking. On an established WAL
        // file, reuse the metadata statement and skip first-writer setup.
        db.conn.busy_timeout(std::time::Duration::ZERO)?;
        let has_metadata = db.conn.prepare_cached(METADATA_VALUE_SQL).is_ok();
        let fresh = !has_metadata && matches!(Self::empty_schema(&db.conn), Ok(true));
        if create && fresh {
            Self::request_fresh_auto_vacuum(&mut db.conn)?;
        }
        let ready = has_metadata && matches!(Self::in_wal(&db.conn), Ok(true));
        db.conn.busy_timeout(crate::sqlite::BUSY_TIMEOUT)?;

        let created = if ready {
            false
        } else {
            let started = std::time::Instant::now();
            let wal = db.conn.execute_batch("PRAGMA journal_mode=WAL;");
            let created = db.bootstrap_primary(wal, fresh, started)?;
            db.conn.busy_timeout(crate::sqlite::BUSY_TIMEOUT)?;
            created
        };
        db.conn
            .execute_batch("PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY;")?;
        if !created {
            db.initialize_schema()?;
        }
        Ok(db)
    }

    // Called with zero busy timeout, before WAL can create a database header.
    fn request_fresh_auto_vacuum(conn: &mut Connection) -> rusqlite::Result<()> {
        let attempt = conn.transaction().and_then(|tx| {
            // A peer can create an INCREMENTAL header without any tables.
            // Pin the page count until the mode request commits or rolls back.
            let pages: i64 = tx.pragma_query_value(None, "page_count", |row| row.get(0))?;
            if pages == 0 {
                tx.execute_batch("PRAGMA main.auto_vacuum=FULL;")?;
            }
            tx.commit()
        });
        // A failed optional request must leave no active transaction.
        match attempt {
            Err(err) if !conn.is_autocommit() => Err(err),
            _ => Ok(()),
        }
    }

    fn empty_schema(conn: &Connection) -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM main.sqlite_schema)",
            [],
            |row| row.get(0),
        )
    }

    fn in_wal(conn: &Connection) -> rusqlite::Result<bool> {
        conn.query_row("PRAGMA journal_mode", [], |row| {
            Ok(row.get_ref(0)?.as_str()? == "wal")
        })
    }

    fn bootstrap_primary(
        &self,
        wal: rusqlite::Result<()>,
        was_empty: bool,
        started: std::time::Instant,
    ) -> Result<bool, GitAiError> {
        let conn = &self.conn;
        let busy = |err: &rusqlite::Error| {
            err.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                && conn.is_autocommit()
        };
        // Competing journal upgrades can report BUSY without invoking the busy handler.
        let deferred = match wal {
            Ok(()) => None,
            Err(err) if busy(&err) => Some(err),
            Err(err) => return Err(err.into()),
        };

        // After a successful WAL request, keep SQLite's normal timeout for
        // schema creation even if the process paused before BEGIN. Only BUSY
        // recovery shares the remaining allowance from the original request.
        let budget =
            || conn.busy_timeout(crate::sqlite::BUSY_TIMEOUT.saturating_sub(started.elapsed()));
        let schema_budget = || match deferred {
            Some(_) => budget(),
            None => Ok(()),
        };

        // A peer may have finished since the probe. Never request a writer on
        // that basis alone or upgrade a read transaction into a writer.
        schema_budget()?;
        let empty = Self::empty_schema(conn)?;
        let mut created = false;
        if empty {
            // Reserve the commit lock up front in rollback mode. In WAL this
            // is equivalent to IMMEDIATE and still allows readers.
            schema_budget()?;
            let lock = rusqlite::TransactionBehavior::Exclusive;
            match rusqlite::Transaction::new_unchecked(conn, lock) {
                Ok(tx) => {
                    if Self::empty_schema(&tx)? {
                        self.migrate_schema(Some(&tx))?;
                        schema_budget()?;
                        tx.commit()?;
                        created = true;
                    } else {
                        tx.rollback()?;
                    }
                }
                Err(err) if busy(&err) => {
                    budget()?;
                    if Self::empty_schema(conn)? {
                        return Err(err.into());
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }

        if let Some(err) = deferred {
            budget()?;
            if !Self::in_wal(conn)? {
                if !was_empty && !empty {
                    return Err(err.into());
                }
                // The schema creator may still be switching to WAL. Allow one
                // switch, then only a read to verify a competing winner.
                budget()?;
                let attempt: rusqlite::Result<String> =
                    conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0));
                match attempt {
                    Ok(mode) if mode == "wal" => {}
                    Ok(_) => return Err(err.into()),
                    Err(err) if busy(&err) => {
                        budget()?;
                        Self::confirm_peer_wal(conn, err)?;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        }
        Ok(created)
    }

    fn confirm_peer_wal(conn: &Connection, busy: rusqlite::Error) -> rusqlite::Result<()> {
        // Refresh the pager in a new read transaction before trusting its mode.
        let tx = conn.unchecked_transaction()?;
        Self::empty_schema(&tx)?;
        let wal = Self::in_wal(&tx)?;
        tx.rollback()?;
        if !wal {
            return Err(busy);
        }
        Ok(())
    }

    fn new_fallback() -> Result<Self, GitAiError> {
        let temp_path = std::env::temp_dir().join("git-ai-metrics-db-failed");
        Self::new_fallback_at_path(&temp_path)
    }

    fn new_fallback_at_path(path: &std::path::Path) -> Result<Self, GitAiError> {
        let conn = crate::sqlite::open_with_memory_limits(path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA temp_store=MEMORY;
            "#,
        )?;

        let mut db = Self {
            conn,
            is_fallback: true,
        };
        db.initialize_schema()?;
        Ok(db)
    }

    #[cfg(test)]
    pub(crate) fn new_temp_for_tests() -> Result<(Self, tempfile::TempDir), GitAiError> {
        let temp_dir = tempfile::TempDir::new()?;
        let db_path = temp_dir.path().join("metrics.db");
        let conn = crate::sqlite::open_with_memory_limits(&db_path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            "#,
        )?;

        let mut db = Self::from_connection(conn);
        db.initialize_schema()?;

        Ok((db, temp_dir))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn open_at_path(path: &std::path::Path) -> Result<Self, GitAiError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = crate::sqlite::open_with_memory_limits(path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA temp_store=MEMORY;
            "#,
        )?;

        let mut db = Self::from_connection(conn);
        db.initialize_schema()?;

        Ok(db)
    }

    /// Get database path: ~/.git-ai/internal/metrics-db
    fn database_path() -> Result<PathBuf, GitAiError> {
        // Allow test override via environment variable
        #[cfg(any(test, feature = "test-support"))]
        if let Ok(test_path) = std::env::var("GIT_AI_TEST_METRICS_DB_PATH") {
            return Ok(PathBuf::from(test_path));
        }

        let home = dirs::home_dir()
            .ok_or_else(|| GitAiError::Generic("Could not determine home directory".to_string()))?;
        Ok(home.join(".git-ai").join("internal").join("metrics-db"))
    }

    /// Only the primary database may supply a shared retention limit.
    pub(crate) fn usage_retention(arg: &str) -> Result<Option<NonZeroU32>, GitAiError> {
        let days = match arg {
            "show" | "reset" => None,
            value => Some(parse_retention_days(value.trim_start_matches('0'))?),
        };
        let path = Self::database_path()?;
        if !path.is_absolute() {
            return Err(GitAiError::Generic(
                "Expected an absolute metrics DB path.".into(),
            ));
        }
        // Neither show nor reset should create a missing primary.
        if days.is_none()
            && let Err(err) = path.symlink_metadata()
        {
            return match err.kind() {
                std::io::ErrorKind::NotFound => Ok(None),
                _ => Err(err.into()),
            };
        }
        let mut db = match arg {
            "show" => {
                let conn = crate::sqlite::open_with_flags_and_memory_limits(
                    path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )?;
                return saved_retention_days(&conn);
            }
            "reset" => Self::from_connection(crate::sqlite::open_with_flags_and_memory_limits(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            )?),
            _ => Self::open_primary(path)?,
        };
        db.set_retention_days(days)?;
        Ok(days)
    }

    fn set_retention_days(&mut self, days: Option<NonZeroU32>) -> Result<(), GitAiError> {
        if self.is_fallback || self.conn.path().is_none_or(str::is_empty) {
            return Err(GitAiError::Generic(
                "Expected the primary metrics DB.".into(),
            ));
        }
        let tx = self.conn.transaction()?;
        if let Some(days) = days {
            tx.execute(
                "INSERT INTO schema_metadata (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![RETENTION_DAYS, days.get()],
            )?;
        } else {
            tx.execute(
                "DELETE FROM schema_metadata WHERE key = ?1",
                [RETENTION_DAYS],
            )?;
        }
        // Never report a reset if the old, shorter limit is still in effect.
        if saved_retention_days(&tx)? != days {
            return Err(GitAiError::Generic("Retention was not updated.".into()));
        }
        tx.commit()?;
        Ok(())
    }

    /// Initialize schema and handle migrations
    fn initialize_schema(&mut self) -> Result<(), GitAiError> {
        self.migrate_schema(None)
    }

    fn migrate_schema(
        &self,
        creation: Option<&rusqlite::Transaction<'_>>,
    ) -> Result<(), GitAiError> {
        // FAST PATH: Check if database is already at current version
        let read_version = |conn: &Connection| {
            let mut stmt = conn.prepare_cached(METADATA_VALUE_SQL)?;
            stmt.query_row(["version"], |row| {
                let version_str: String = row.get(0)?;
                version_str
                    .parse::<usize>()
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })
        };

        if creation.is_none()
            && let Ok(current_version) = read_version(&self.conn)
        {
            if current_version == SCHEMA_VERSION {
                return Ok(());
            }
            if current_version > SCHEMA_VERSION {
                return Err(GitAiError::Generic(format!(
                    "Metrics database schema version {} is newer than supported version {}. \
                     Please upgrade git-ai to the latest version.",
                    current_version, SCHEMA_VERSION
                )));
            }
        }

        // Create schema_metadata table
        self.conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS schema_metadata (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL
            );
            "#,
        )?;

        // Get current schema version (0 if brand new database)
        let current_version = if creation.is_some() {
            0
        } else {
            read_version(&self.conn).unwrap_or(0)
        };

        // Apply all missing migrations sequentially
        for target_version in current_version..SCHEMA_VERSION {
            self.apply_migration(target_version, creation)?;

            // Use an upsert so concurrent initializers do not race on version row creation.
            self.conn.execute(
                r#"
                INSERT INTO schema_metadata (key, value)
                VALUES ('version', ?1)
                ON CONFLICT(key) DO UPDATE SET
                    value = excluded.value
                WHERE CAST(schema_metadata.value AS INTEGER) < CAST(excluded.value AS INTEGER)
                "#,
                params![(target_version + 1).to_string()],
            )?;
        }

        Ok(())
    }

    /// Apply a single migration
    fn apply_migration(
        &self,
        from_version: usize,
        creation: Option<&rusqlite::Transaction<'_>>,
    ) -> Result<(), GitAiError> {
        if from_version >= MIGRATIONS.len() {
            return Err(GitAiError::Generic(format!(
                "No migration defined for version {} -> {}",
                from_version,
                from_version + 1
            )));
        }

        if from_version == 2 {
            self.add_row_level_retry_columns()?;
        }
        if from_version == 3 {
            self.add_event_metadata_columns()?;
        }

        let migration_sql = MIGRATIONS[from_version];
        if let Some(tx) = creation {
            tx.execute_batch(migration_sql)?;
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch(migration_sql)?;
        tx.commit()?;

        Ok(())
    }

    fn add_row_level_retry_columns(&self) -> Result<(), GitAiError> {
        for (name, sql) in [
            (
                "delivered_ts",
                "ALTER TABLE metrics ADD COLUMN delivered_ts INTEGER",
            ),
            (
                "attempts",
                "ALTER TABLE metrics ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "last_sync_error",
                "ALTER TABLE metrics ADD COLUMN last_sync_error TEXT",
            ),
            (
                "last_sync_at",
                "ALTER TABLE metrics ADD COLUMN last_sync_at INTEGER",
            ),
            (
                "next_retry_at",
                "ALTER TABLE metrics ADD COLUMN next_retry_at INTEGER NOT NULL DEFAULT 0",
            ),
            (
                "processing_started_at",
                "ALTER TABLE metrics ADD COLUMN processing_started_at INTEGER",
            ),
        ] {
            self.add_column_if_missing("metrics", name, sql)?;
        }
        Ok(())
    }

    fn add_event_metadata_columns(&self) -> Result<(), GitAiError> {
        for (name, sql) in [
            (
                "event_ts",
                "ALTER TABLE metrics ADD COLUMN event_ts INTEGER DEFAULT NULL",
            ),
            (
                "event_kind",
                "ALTER TABLE metrics ADD COLUMN event_kind INTEGER DEFAULT NULL",
            ),
            (
                "trace_id",
                "ALTER TABLE metrics ADD COLUMN trace_id TEXT DEFAULT NULL",
            ),
            (
                "session_id",
                "ALTER TABLE metrics ADD COLUMN session_id TEXT DEFAULT NULL",
            ),
            (
                "parent_session_id",
                "ALTER TABLE metrics ADD COLUMN parent_session_id TEXT DEFAULT NULL",
            ),
            (
                "tool",
                "ALTER TABLE metrics ADD COLUMN tool TEXT DEFAULT NULL",
            ),
            (
                "external_session_id",
                "ALTER TABLE metrics ADD COLUMN external_session_id TEXT DEFAULT NULL",
            ),
            (
                "external_parent_session_id",
                "ALTER TABLE metrics ADD COLUMN external_parent_session_id TEXT DEFAULT NULL",
            ),
            (
                "external_event_id",
                "ALTER TABLE metrics ADD COLUMN external_event_id TEXT DEFAULT NULL",
            ),
            (
                "external_parent_event_id",
                "ALTER TABLE metrics ADD COLUMN external_parent_event_id TEXT DEFAULT NULL",
            ),
            (
                "external_tool_use_id",
                "ALTER TABLE metrics ADD COLUMN external_tool_use_id TEXT DEFAULT NULL",
            ),
        ] {
            self.add_column_if_missing("metrics", name, sql)?;
        }
        Ok(())
    }

    fn add_column_if_missing(
        &self,
        table: &str,
        column: &str,
        alter_sql: &str,
    ) -> Result<(), GitAiError> {
        if self.column_exists(table, column)? {
            return Ok(());
        }

        match self.conn.execute(alter_sql, []) {
            Ok(_) => Ok(()),
            Err(rusqlite::Error::SqliteFailure(_, Some(message)))
                if message.contains("duplicate column name") =>
            {
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    fn column_exists(&self, table: &str, column: &str) -> Result<bool, GitAiError> {
        let count: i64 = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"),
            params![column],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Insert undelivered events as JSON strings.
    pub fn insert_events(&mut self, events: &[String]) -> Result<Vec<i64>, GitAiError> {
        self.insert_events_with_delivered_ts(events, None)
    }

    /// Insert events as JSON strings, optionally marking them delivered immediately.
    pub fn insert_events_with_delivered_ts(
        &mut self,
        events: &[String],
        delivered_ts: Option<u64>,
    ) -> Result<Vec<i64>, GitAiError> {
        if events.is_empty() {
            return Ok(Vec::new());
        }

        let tx = self.conn.transaction()?;
        let mut ids = Vec::with_capacity(events.len());

        {
            let mut stmt = tx.prepare_cached(
                r#"
                INSERT INTO metrics (
                    event_json,
                    delivered_ts,
                    event_ts,
                    event_kind,
                    trace_id,
                    session_id,
                    parent_session_id,
                    tool,
                    external_session_id,
                    external_parent_session_id,
                    external_event_id,
                    external_parent_event_id,
                    external_tool_use_id
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                "#,
            )?;

            for event_json in events {
                let metadata = extract_metric_event_metadata(event_json);
                let event_ts = metadata.as_ref().map(|m| i64::from(m.event_ts));
                let event_kind = metadata.as_ref().map(|m| i64::from(m.event_kind));
                let delivered_ts = delivered_ts.map(|ts| ts as i64);

                stmt.execute(params![
                    event_json,
                    delivered_ts,
                    event_ts,
                    event_kind,
                    metadata.as_ref().and_then(|m| m.trace_id.as_deref()),
                    metadata.as_ref().and_then(|m| m.session_id.as_deref()),
                    metadata
                        .as_ref()
                        .and_then(|m| m.parent_session_id.as_deref()),
                    metadata.as_ref().and_then(|m| m.tool.as_deref()),
                    metadata
                        .as_ref()
                        .and_then(|m| m.external_session_id.as_deref()),
                    metadata
                        .as_ref()
                        .and_then(|m| m.external_parent_session_id.as_deref()),
                    metadata
                        .as_ref()
                        .and_then(|m| m.external_event_id.as_deref()),
                    metadata
                        .as_ref()
                        .and_then(|m| m.external_parent_event_id.as_deref()),
                    metadata
                        .as_ref()
                        .and_then(|m| m.external_tool_use_id.as_deref()),
                ])?;
                ids.push(tx.last_insert_rowid());
            }
        }

        tx.commit()?;
        // A cleanup failure must not invite a retry of these committed inserts.
        let _ = self.prune_old_metrics_if_due();
        Ok(ids)
    }

    /// Atomically claim a due batch of pending metrics for upload.
    pub fn dequeue_pending_batch(&mut self, limit: usize) -> Result<Vec<MetricRecord>, GitAiError> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let now = current_unix_ts();
        self.release_stale_processing_locks(now)?;

        let tx = self.conn.transaction()?;
        let ids = {
            let mut stmt = tx.prepare(RETRYABLE_METRIC_IDS_SQL)?;
            let rows = stmt.query_map(params![now as i64, limit as i64], |row| {
                row.get::<_, i64>(0)
            })?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            ids
        };

        if ids.is_empty() {
            tx.commit()?;
            return Ok(Vec::new());
        }

        let mut locked_ids = Vec::with_capacity(ids.len());
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE metrics \
                 SET processing_started_at = ?1 \
                 WHERE id = ?2 \
                   AND delivered_ts IS NULL \
                   AND processing_started_at IS NULL",
            )?;
            for id in ids {
                if stmt.execute(params![now as i64, id])? > 0 {
                    locked_ids.push(id);
                }
            }
        }

        let mut records = Vec::with_capacity(locked_ids.len());
        {
            let mut stmt = tx.prepare_cached(
                "SELECT id, event_json, attempts, next_retry_at FROM metrics WHERE id = ?1",
            )?;
            for id in locked_ids {
                records.push(stmt.query_row(params![id], |row| {
                    Ok(MetricRecord {
                        id: row.get(0)?,
                        event_json: row.get(1)?,
                        attempts: row.get::<_, i64>(2)?.max(0) as u32,
                        next_retry_at: row.get::<_, i64>(3)?.max(0) as u64,
                    })
                })?);
            }
        }

        tx.commit()?;
        Ok(records)
    }

    /// Mark records as delivered after a successful upload.
    pub fn mark_records_delivered(
        &mut self,
        ids: &[i64],
        delivered_ts: u64,
    ) -> Result<(), GitAiError> {
        if ids.is_empty() {
            return Ok(());
        }

        let tx = self.conn.transaction()?;

        {
            let mut stmt = tx.prepare_cached(
                "UPDATE metrics \
                 SET delivered_ts = ?1, processing_started_at = NULL \
                 WHERE id = ?2 AND delivered_ts IS NULL",
            )?;

            for id in ids {
                stmt.execute(params![delivered_ts as i64, id])?;
            }
        }

        tx.commit()?;
        // Delivery is already committed even if the cleanup transaction fails.
        let _ = self.prune_old_metrics_if_due();
        Ok(())
    }

    /// Mark records as failed and schedule their next row-level retry.
    pub fn mark_records_failed(
        &mut self,
        ids: &[i64],
        error: &str,
        failed_at: u64,
    ) -> Result<(), GitAiError> {
        if ids.is_empty() {
            return Ok(());
        }

        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                r#"
                UPDATE metrics
                SET processing_started_at = NULL,
                    attempts = attempts + 1,
                    last_sync_error = ?1,
                    last_sync_at = ?2,
                    next_retry_at = ?2 + CASE
                        WHEN attempts + 1 <= 1 THEN 300
                        WHEN attempts + 1 = 2 THEN 1800
                        WHEN attempts + 1 = 3 THEN 7200
                        WHEN attempts + 1 = 4 THEN 21600
                        WHEN attempts + 1 = 5 THEN 43200
                        ELSE 86400
                    END
                WHERE id = ?3 AND delivered_ts IS NULL
                "#,
            )?;

            for id in ids {
                stmt.execute(params![error, failed_at as i64, id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Mark records as permanently undeliverable while retaining them in history.
    pub fn mark_records_undeliverable(
        &mut self,
        records: &[(i64, String)],
        failed_at: u64,
    ) -> Result<(), GitAiError> {
        if records.is_empty() {
            return Ok(());
        }

        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE metrics \
                 SET processing_started_at = NULL, \
                     attempts = ?1, \
                     last_sync_error = ?2, \
                     last_sync_at = ?3, \
                     next_retry_at = ?3 \
                 WHERE id = ?4 AND delivered_ts IS NULL",
            )?;

            for (id, error) in records {
                stmt.execute(params![
                    MAX_METRIC_UPLOAD_ATTEMPTS as i64,
                    error,
                    failed_at as i64,
                    id
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Get count of pending metrics that are currently eligible for upload.
    pub fn count_retryable(&self) -> Result<usize, GitAiError> {
        let now = current_unix_ts();
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM metrics \
             WHERE delivered_ts IS NULL \
               AND processing_started_at IS NULL \
               AND next_retry_at <= ?1 \
               AND attempts < 6",
            params![now as i64],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    /// Reset matching metric rows so the telemetry worker can deliver them again.
    ///
    /// Bounds are event timestamps and form a half-open `[from_ts, to_ts)` range.
    /// Passing no bounds resets all rows, including malformed legacy rows that do
    /// not have cached event metadata.
    pub fn reingest_metrics(
        &mut self,
        from_ts: Option<u32>,
        to_ts: Option<u32>,
    ) -> Result<usize, GitAiError> {
        match (from_ts, to_ts) {
            (Some(from_ts), Some(to_ts)) if from_ts < to_ts => {
                // Legacy rows predate cached event metadata. Reuse the existing
                // bounded-batch backfill before applying an event-time filter so
                // valid historical events are not silently missed.
                if !self.event_metadata_backfill_completed()? {
                    self.backfill_event_metadata()?;
                }
            }
            (None, None) => {}
            _ => Err(GitAiError::Generic(
                "metrics reingestion requires no bounds or an ordered from/to pair".to_string(),
            ))?,
        };

        self.conn
            .execute(
                r#"
                UPDATE metrics
                SET delivered_ts = NULL,
                    attempts = 0,
                    last_sync_error = NULL,
                    last_sync_at = NULL,
                    next_retry_at = 0,
                    processing_started_at = NULL
                WHERE processing_started_at IS NULL
                  AND (
                    (?1 IS NULL AND ?2 IS NULL)
                    OR (event_ts >= ?1 AND event_ts < ?2 AND event_kind IS NOT NULL)
                  )
                "#,
                params![from_ts.map(i64::from), to_ts.map(i64::from)],
            )
            .map_err(Into::into)
    }

    /// Summarize local metrics delivery state for user-facing diagnostics.
    pub fn status(&self) -> Result<MetricsStatus, GitAiError> {
        let now = current_unix_ts();
        let (
            total,
            delivered,
            not_delivered,
            pending_retryable,
            waiting_retry,
            processing,
            stopped_after_errors,
            rows_with_errors,
        ): (i64, i64, i64, i64, i64, i64, i64, i64) = self.conn.query_row(
            r#"
            SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN delivered_ts IS NOT NULL THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN delivered_ts IS NULL THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE
                    WHEN delivered_ts IS NULL
                     AND processing_started_at IS NULL
                     AND next_retry_at <= ?1
                     AND attempts < ?2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE
                    WHEN delivered_ts IS NULL
                     AND processing_started_at IS NULL
                     AND next_retry_at > ?1
                     AND attempts < ?2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE
                    WHEN delivered_ts IS NULL
                     AND processing_started_at IS NOT NULL THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE
                    WHEN delivered_ts IS NULL
                     AND attempts >= ?2 THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE
                    WHEN delivered_ts IS NULL
                     AND last_sync_error IS NOT NULL
                     AND last_sync_error != '' THEN 1 ELSE 0 END), 0)
            FROM metrics
            "#,
            params![now as i64, MAX_METRIC_UPLOAD_ATTEMPTS as i64],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )?;

        let latest_error: Option<String> = self
            .conn
            .query_row(
                "SELECT last_sync_error FROM metrics \
                 WHERE delivered_ts IS NULL \
                   AND last_sync_error IS NOT NULL \
                   AND last_sync_error != '' \
                 ORDER BY COALESCE(last_sync_at, 0) DESC, id DESC \
                 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;

        Ok(MetricsStatus {
            total: total as usize,
            delivered: delivered as usize,
            not_delivered: not_delivered as usize,
            pending_retryable: pending_retryable as usize,
            waiting_retry: waiting_retry as usize,
            processing: processing as usize,
            stopped_after_errors: stopped_after_errors as usize,
            rows_with_errors: rows_with_errors as usize,
            latest_error,
        })
    }

    fn release_stale_processing_locks(&mut self, now: u64) -> Result<(), GitAiError> {
        let stale_before = now.saturating_sub(METRIC_PROCESSING_LOCK_TIMEOUT_SECS);
        self.conn.execute(
            "UPDATE metrics \
             SET processing_started_at = NULL \
             WHERE delivered_ts IS NULL \
               AND processing_started_at IS NOT NULL \
               AND processing_started_at < ?1",
            params![stale_before as i64],
        )?;
        Ok(())
    }

    /// Delete metric rows outside the local retention window.
    ///
    /// Valid rows are pruned by event timestamp, regardless of delivery state. Malformed
    /// rows cannot be aged by event timestamp, so delivered malformed rows fall back to
    /// `delivered_ts`.
    fn prune_old_metrics_if_due(&mut self) -> Result<(), GitAiError> {
        self.prune_old_metrics_at(current_unix_ts())
    }

    fn prune_is_due(conn: &Connection, now: u64) -> Result<bool, GitAiError> {
        let last_prune: Option<i64> = conn
            .prepare_cached(METADATA_VALUE_SQL)?
            .query_row([LAST_PRUNE_TS], |row| row.get(0))
            .optional()?
            .and_then(|v: String| v.parse().ok());

        Ok(last_prune.is_none_or(|last| {
            now.saturating_sub(last as u64) >= Self::METRICS_PRUNE_INTERVAL_SECS
        }))
    }

    /// An unreadable or untrusted policy must neither prune nor fail a committed save.
    fn prune_cutoff(conn: &Connection, now: u64, is_fallback: bool) -> Option<u64> {
        let age = match saved_retention_days(conn).ok()? {
            None => Self::METRICS_RETENTION_SECS,
            Some(_) if is_fallback => return None,
            Some(days) => u64::from(days.get()) * 86_400,
        };
        Some(now.saturating_sub(age))
    }

    fn prune_old_metrics_at(&mut self, now: u64) -> Result<(), GitAiError> {
        if !Self::prune_is_due(&self.conn, now)? {
            return Ok(());
        }

        let Some(cutoff) = Self::prune_cutoff(&self.conn, now, self.is_fallback) else {
            return Ok(());
        };
        let rows = self.old_metric_row_ids(cutoff)?;
        self.commit_prune(now, rows)
    }

    fn commit_prune(&mut self, now: u64, rows: PruneCandidates) -> Result<(), GitAiError> {
        // Read the gate in a fresh writer snapshot. A peer may have finished while
        // we scanned or while SQLite was acquiring the write lock.
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // A reset or other change invalidates a scan using a different cutoff.
        if !Self::prune_is_due(&tx, now)?
            || Self::prune_cutoff(&tx, now, self.is_fallback) != Some(rows.cutoff)
        {
            tx.rollback()?;
            return Ok(());
        }
        let require_one = |changed| match changed {
            1 => Ok(()),
            _ => Err(GitAiError::Generic("Incomplete metrics cleanup.".into())),
        };
        let mut stamp = tx.prepare_cached(
            "INSERT INTO schema_metadata (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )?;
        require_one(stamp.execute(params![LAST_PRUNE_TS, now])?)?;
        let (undated, dated) = rows.ids.split_at(rows.undated_len);
        if !dated.is_empty() {
            let mut stmt = tx.prepare_cached("DELETE FROM metrics WHERE id = ?1")?;
            for id in dated {
                require_one(stmt.execute(params![id])?)?;
            }
        }
        if !undated.is_empty() {
            let mut stmt = tx.prepare_cached(
                "DELETE FROM metrics WHERE id = ?1 AND typeof(delivered_ts) = 'integer'
                 AND delivered_ts >= 0 AND delivered_ts < ?2",
            )?;
            stmt.raw_bind_parameter(2, rows.cutoff)?;
            for id in undated {
                stmt.raw_bind_parameter(1, id)?;
                let changed = stmt.raw_execute()?;
                if changed == 0 {
                    // Distinguish a requeue or redelivery from an ignored eligible DELETE.
                    let delivery: Option<i64> = tx
                        .prepare_cached("SELECT delivered_ts FROM metrics WHERE id = ?1")?
                        .query_row([id], |r| r.get(0))?;
                    if delivery.is_none_or(|ts| ts < 0 || ts as u64 >= rows.cutoff) {
                        continue;
                    }
                }
                require_one(changed)?;
            }
        }
        // Every dated row was deleted. Compare under the writer lock so an
        // older removal cannot overwrite a newer date from another connection.
        if let Some(ts) = rows.newest
            && latest_pruned_event_ts(&tx)?.is_none_or(|previous| ts > previous)
        {
            require_one(stamp.execute(params![LATEST_PRUNED_EVENT_TS, ts])?)?;
        }
        drop(stamp);
        tx.commit()?;

        Ok(())
    }

    fn old_metric_row_ids(&self, cutoff: u64) -> Result<PruneCandidates, GitAiError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, event_json, event_ts, delivered_ts FROM metrics ORDER BY id ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut ids = Vec::new();
        let mut undated_len = 0;
        let mut newest = None;
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            // Borrow the payload, preserving TEXT and UTF-8 checks even with a cached date.
            let event_json = match row.get_ref(1)? {
                ValueRef::Text(bytes) => std::str::from_utf8(bytes).map_err(|err| {
                    rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(err))
                }),
                other => Err(rusqlite::Error::InvalidColumnType(
                    1,
                    "event_json".into(),
                    other.data_type(),
                )),
            }?;
            let event_ts: Option<i64> = row.get(2)?;
            let delivered_ts: Option<i64> = row.get(3)?;
            let date = event_ts
                .and_then(|ts| u64::try_from(ts).ok())
                .or_else(|| extract_metric_event_ts(event_json).map(u64::from));
            let age_ts = date.or_else(|| delivered_ts.and_then(|ts| u64::try_from(ts).ok()));
            if age_ts.is_some_and(|ts| ts < cutoff) {
                ids.push(id);
                if date.is_none() {
                    // Partition delivery-only IDs into the prefix without a second vector.
                    let last = ids.len() - 1;
                    ids.swap(undated_len, last);
                    undated_len += 1;
                } else {
                    newest = newest.max(date);
                }
            }
        }

        Ok(PruneCandidates {
            ids,
            undated_len,
            cutoff,
            newest,
        })
    }

    /// Get count of pending metrics.
    pub fn count(&self) -> Result<usize, GitAiError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM metrics WHERE delivered_ts IS NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    /// Read the window and its latest pruned event from the same snapshot.
    /// The date covers all repositories and event types, even for a filtered report.
    pub(crate) fn usage_history(
        &self,
        since_ts: u32,
        repo_filter: Option<&str>,
        event_ids: &[u16],
    ) -> Result<(Vec<MetricHistoryRecord>, Option<u64>), GitAiError> {
        let tx = self.conn.unchecked_transaction()?;
        let pruned = latest_pruned_event_ts(&tx)?.filter(|&ts| ts >= u64::from(since_ts));
        let records = self.get_metric_history(since_ts, repo_filter, event_ids)?;
        tx.commit()?;
        Ok((records, pruned))
    }

    /// Query persisted metric rows since `since_ts` (Unix seconds).
    ///
    /// When `repo_filter` is `Some(url)`, only events matching that repo_url are returned.
    /// An empty string `""` is a sentinel meaning "events with no repo_url (NULL)".
    /// When `None`, all events are returned regardless of repo.
    pub fn get_metric_history(
        &self,
        since_ts: u32,
        repo_filter: Option<&str>,
        event_ids: &[u16],
    ) -> Result<Vec<MetricHistoryRecord>, GitAiError> {
        let mut stmt = self
            .conn
            .prepare("SELECT event_json, event_ts, event_kind FROM metrics WHERE event_ts IS NULL OR event_ts >= ?1 ORDER BY id ASC")?;
        let rows = stmt.query_map(params![since_ts as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?;

        let mut records = Vec::new();
        for row in rows {
            let (event_json, _cached_ts, cached_kind) = row?;
            if let Some(kind) = cached_kind
                && (0..=u16::MAX as i64).contains(&kind)
                && !event_ids.contains(&(kind as u16))
            {
                continue;
            }

            let Ok(event) = serde_json::from_str::<MetricEvent>(&event_json) else {
                continue;
            };

            if event.timestamp < since_ts || !event_ids.contains(&event.event_id) {
                continue;
            }

            let repo_url = sparse_get_string(&event.attrs, attr_pos::REPO_URL).flatten();
            let repo_matches = match repo_filter {
                None => true,
                Some("") => repo_url.is_none(),
                Some(filter) => repo_url.as_deref().is_some_and(|url| url.contains(filter)),
            };
            if !repo_matches {
                continue;
            }

            records.push(MetricHistoryRecord {
                event_id: event.event_id,
                ts: event.timestamp,
                repo_url,
                event,
            });
        }

        Ok(records)
    }

    pub(crate) fn session_event_candidates_near_timestamps(
        &self,
        timestamps_ns: &[u128],
        window_ns: u128,
    ) -> Result<Vec<SessionEventRecoveryCandidate>, GitAiError> {
        if timestamps_ns.is_empty() {
            return Ok(Vec::new());
        }

        let Some((min_event_ts, max_event_ts)) =
            event_ts_bounds_for_ns_windows(timestamps_ns, window_ns)
        else {
            return Ok(Vec::new());
        };

        let mut stmt = self.conn.prepare(
            r#"
            SELECT
                id,
                event_json,
                event_ts,
                session_id,
                trace_id,
                tool,
                external_session_id,
                external_tool_use_id
            FROM metrics
            WHERE event_kind = ?1
              AND event_ts >= ?2
              AND event_ts <= ?3
              AND session_id IS NOT NULL
              AND session_id != ''
              AND tool IS NOT NULL
              AND tool != ''
              AND tool != 'mock_ai'
              AND external_session_id IS NOT NULL
              AND external_session_id != ''
            ORDER BY id ASC
            "#,
        )?;
        let rows = stmt.query_map(
            params![
                MetricEventId::SessionEvent as i64,
                min_event_ts as i64,
                max_event_ts as i64
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            },
        )?;

        let mut candidates = Vec::new();
        for row in rows {
            let (
                row_id,
                event_json,
                event_ts,
                session_id,
                trace_id,
                tool,
                external_session_id,
                external_tool_use_id,
            ) = row?;
            if event_ts < 0 || event_ts > u32::MAX as i64 {
                continue;
            }
            let event_ts = event_ts as u32;
            if min_distance_to_event_ts(timestamps_ns, event_ts)
                .is_none_or(|distance| distance > window_ns)
            {
                continue;
            }

            let (repo_url, model) = recovery_attrs_from_event_json(&event_json);
            candidates.push(SessionEventRecoveryCandidate {
                row_id,
                event_ts,
                session_id,
                trace_id,
                tool,
                model,
                external_session_id,
                external_tool_use_id,
                repo_url,
            });
        }

        Ok(candidates)
    }

    pub(crate) fn latest_session_event_candidates_for_tools(
        &self,
        tools: &[&str],
    ) -> Result<Vec<SessionEventRecoveryCandidate>, GitAiError> {
        if tools.is_empty() {
            return Ok(Vec::new());
        }

        let placeholders = std::iter::repeat_n("?", tools.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            r#"
            SELECT
                id,
                event_json,
                event_ts,
                session_id,
                trace_id,
                tool,
                external_session_id,
                external_tool_use_id
            FROM metrics
            WHERE event_kind = ?1
              AND tool IN ({placeholders})
              AND event_ts IS NOT NULL
              AND session_id IS NOT NULL
              AND session_id != ''
              AND tool IS NOT NULL
              AND tool != ''
              AND tool != 'mock_ai'
              AND external_session_id IS NOT NULL
              AND external_session_id != ''
            ORDER BY event_ts DESC, id DESC
            LIMIT 100
            "#
        );

        let mut values = Vec::with_capacity(tools.len() + 1);
        values.push(rusqlite::types::Value::Integer(
            MetricEventId::SessionEvent as i64,
        ));
        values.extend(
            tools
                .iter()
                .map(|tool| rusqlite::types::Value::Text((*tool).to_string())),
        );

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })?;

        let mut candidates = Vec::new();
        for row in rows {
            let (
                row_id,
                event_json,
                event_ts,
                session_id,
                trace_id,
                tool,
                external_session_id,
                external_tool_use_id,
            ) = row?;
            if event_ts < 0 || event_ts > u32::MAX as i64 {
                continue;
            }

            let (repo_url, model) = recovery_attrs_from_event_json(&event_json);
            candidates.push(SessionEventRecoveryCandidate {
                row_id,
                event_ts: event_ts as u32,
                session_id,
                trace_id,
                tool,
                model,
                external_session_id,
                external_tool_use_id,
                repo_url,
            });
        }

        Ok(candidates)
    }

    /// Backfill cached event metadata for one bounded batch of legacy rows.
    pub fn backfill_event_metadata_batch(
        &mut self,
        limit: usize,
    ) -> Result<MetricMetadataBackfillSummary, GitAiError> {
        self.backfill_event_metadata_batch_after(0, limit)
            .map(|(summary, _)| summary)
    }

    pub(crate) fn event_metadata_backfill_completed(&self) -> Result<bool, GitAiError> {
        let completed: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM schema_metadata WHERE key = ?1",
                params![EVENT_METADATA_BACKFILL_COMPLETED_KEY],
                |row| row.get(0),
            )
            .optional()?;
        Ok(completed.as_deref() == Some("1"))
    }

    /// Backfill one bounded batch, permanently marking the one-time migration complete
    /// after a successful scan reaches the end of the table.
    pub(crate) fn backfill_event_metadata_batch_once(
        &mut self,
        after_id: i64,
        limit: usize,
    ) -> Result<(MetricMetadataBackfillSummary, Option<i64>), GitAiError> {
        if limit == 0 || self.event_metadata_backfill_completed()? {
            return Ok((MetricMetadataBackfillSummary::default(), None));
        }

        let result = self.backfill_event_metadata_batch_after(after_id, limit)?;
        if result.0.scanned < limit {
            self.conn.execute(
                "INSERT OR REPLACE INTO schema_metadata (key, value) VALUES (?1, '1')",
                params![EVENT_METADATA_BACKFILL_COMPLETED_KEY],
            )?;
        }
        Ok(result)
    }

    /// Backfill cached event metadata for all currently eligible legacy rows.
    pub fn backfill_event_metadata(&mut self) -> Result<MetricMetadataBackfillSummary, GitAiError> {
        let mut total = MetricMetadataBackfillSummary::default();
        let mut after_id = 0;

        loop {
            let (summary, last_id) =
                self.backfill_event_metadata_batch_once(after_id, METADATA_BACKFILL_BATCH_SIZE)?;
            total.scanned += summary.scanned;
            total.updated += summary.updated;

            let Some(id) = last_id else {
                break;
            };
            after_id = id;

            if summary.scanned < METADATA_BACKFILL_BATCH_SIZE {
                break;
            }
        }

        Ok(total)
    }

    pub(crate) fn backfill_event_metadata_batch_after(
        &mut self,
        after_id: i64,
        limit: usize,
    ) -> Result<(MetricMetadataBackfillSummary, Option<i64>), GitAiError> {
        if limit == 0 {
            return Ok((MetricMetadataBackfillSummary::default(), None));
        }

        let rows = {
            let mut stmt = self.conn.prepare(
                "SELECT id, event_json FROM metrics \
                 WHERE id > ?1 AND (event_ts IS NULL OR event_kind IS NULL) \
                 ORDER BY id ASC \
                 LIMIT ?2",
            )?;
            let mapped = stmt.query_map(params![after_id, limit as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };

        let mut summary = MetricMetadataBackfillSummary {
            scanned: rows.len(),
            updated: 0,
        };
        let last_id = rows.last().map(|(id, _)| *id);
        if rows.is_empty() {
            return Ok((summary, last_id));
        }

        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                r#"
                UPDATE metrics
                SET event_ts = ?1,
                    event_kind = ?2,
                    trace_id = ?3,
                    session_id = ?4,
                    parent_session_id = ?5,
                    tool = ?6,
                    external_session_id = ?7,
                    external_parent_session_id = ?8,
                    external_event_id = ?9,
                    external_parent_event_id = ?10,
                    external_tool_use_id = ?11
                WHERE id = ?12
                "#,
            )?;

            for (id, event_json) in rows {
                let Some(metadata) = extract_metric_event_metadata(&event_json) else {
                    continue;
                };

                stmt.execute(params![
                    i64::from(metadata.event_ts),
                    i64::from(metadata.event_kind),
                    metadata.trace_id.as_deref(),
                    metadata.session_id.as_deref(),
                    metadata.parent_session_id.as_deref(),
                    metadata.tool.as_deref(),
                    metadata.external_session_id.as_deref(),
                    metadata.external_parent_session_id.as_deref(),
                    metadata.external_event_id.as_deref(),
                    metadata.external_parent_event_id.as_deref(),
                    metadata.external_tool_use_id.as_deref(),
                    id,
                ])?;
                summary.updated += 1;
            }
        }
        tx.commit()?;

        Ok((summary, last_id))
    }

    /// Returns whether an `agent_usage` event should be emitted for this prompt_id.
    ///
    /// If emitted, this method also updates the prompt's last-sent timestamp.
    pub fn should_emit_agent_usage(
        &mut self,
        prompt_id: &str,
        now_ts: u64,
        min_interval_secs: u64,
    ) -> Result<bool, GitAiError> {
        if prompt_id.is_empty() {
            return Ok(true);
        }

        let tx = self.conn.transaction()?;
        let existing_ts: Option<i64> = tx
            .query_row(
                "SELECT last_sent_ts FROM agent_usage_throttle WHERE prompt_id = ?1",
                params![prompt_id],
                |row| row.get(0),
            )
            .optional()?;

        let should_emit = existing_ts
            .map(|prev_ts| now_ts.saturating_sub(prev_ts as u64) >= min_interval_secs)
            .unwrap_or(true);

        if should_emit {
            tx.execute(
                r#"
                INSERT INTO agent_usage_throttle (prompt_id, last_sent_ts)
                VALUES (?1, ?2)
                ON CONFLICT(prompt_id) DO UPDATE SET last_sent_ts = excluded.last_sent_ts
                "#,
                params![prompt_id, now_ts as i64],
            )?;
        }

        tx.commit()?;
        Ok(should_emit)
    }
}

fn current_unix_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn event_ts_bounds_for_ns_windows(timestamps_ns: &[u128], window_ns: u128) -> Option<(u32, u32)> {
    let mut min_ts: Option<u32> = None;
    let mut max_ts: Option<u32> = None;
    for timestamp_ns in timestamps_ns {
        let start = timestamp_ns.saturating_sub(window_ns) / NS_PER_SECOND;
        let end = timestamp_ns
            .saturating_add(window_ns)
            .min(u32::MAX as u128 * NS_PER_SECOND)
            / NS_PER_SECOND;
        let start = start.min(u32::MAX as u128) as u32;
        let end = end.min(u32::MAX as u128) as u32;
        min_ts = Some(min_ts.map_or(start, |current| current.min(start)));
        max_ts = Some(max_ts.map_or(end, |current| current.max(end)));
    }
    min_ts.zip(max_ts)
}

fn min_distance_to_event_ts(timestamps_ns: &[u128], event_ts: u32) -> Option<u128> {
    timestamps_ns
        .iter()
        .map(|timestamp_ns| distance_to_event_second(*timestamp_ns, event_ts))
        .min()
}

fn distance_to_event_second(timestamp_ns: u128, event_ts: u32) -> u128 {
    let start_ns = event_ts as u128 * NS_PER_SECOND;
    let end_ns = start_ns.saturating_add(NS_PER_SECOND - 1);
    if timestamp_ns < start_ns {
        start_ns - timestamp_ns
    } else {
        timestamp_ns.saturating_sub(end_ns)
    }
}

fn recovery_attrs_from_event_json(event_json: &str) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_str::<Value>(event_json) else {
        return (None, None);
    };
    let attrs = value.get("a").and_then(Value::as_object);
    (
        sparse_object_string(attrs, attr_pos::REPO_URL),
        sparse_object_string(attrs, attr_pos::MODEL),
    )
}

fn parse_retention_days(value: &str) -> Result<NonZeroU32, GitAiError> {
    if value.len() <= 10
        && !value.starts_with('0')
        && value.bytes().all(|b| b.is_ascii_digit())
        && let Ok(days) = value.parse()
    {
        return Ok(days);
    }
    Err(GitAiError::Generic(
        "Invalid metrics retention days.".into(),
    ))
}

fn saved_retention_days(conn: &Connection) -> Result<Option<NonZeroU32>, GitAiError> {
    conn.prepare_cached(METADATA_VALUE_SQL)?
        .query_row([RETENTION_DAYS], |row| {
            Ok(parse_retention_days(row.get_ref(0)?.as_str()?))
        })
        .optional()?
        .transpose()
}

fn latest_pruned_event_ts(conn: &Connection) -> Result<Option<u64>, GitAiError> {
    conn.prepare_cached(METADATA_VALUE_SQL)?
        .query_row([LATEST_PRUNED_EVENT_TS], |row| {
            Ok(row.get_ref(0)?.as_str()?.parse::<u64>())
        })
        .optional()?
        .transpose()
        .map_err(|_| GitAiError::Generic("Invalid metrics history date.".into()))
}

fn extract_metric_event_ts(event_json: &str) -> Option<u32> {
    use serde::de::{MapAccess, Visitor};
    use serde::{Deserialize, Deserializer};
    use std::borrow::Cow;
    use std::fmt;

    #[derive(Deserialize)]
    #[serde(transparent)]
    struct Key<'a>(#[serde(borrow)] Cow<'a, str>);

    struct EventTime;

    impl<'de> Visitor<'de> for EventTime {
        type Value = Option<u32>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a metrics event")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut ts = None;
            while let Some(Key(key)) = map.next_key()? {
                // Let Value handle its reserved object representations.
                if key.starts_with('$') {
                    return Err(serde::de::Error::custom("reserved key"));
                }
                // Validate every field, including nested numbers and escapes, without
                // retaining the outer map. The last t wins even if it is invalid.
                let field: Value = map.next_value()?;
                if key == "t" {
                    ts = field.as_u64().and_then(|n| u32::try_from(n).ok());
                }
            }
            Ok(ts)
        }
    }

    if !event_json.trim_ascii_start().starts_with('{') {
        return None;
    }
    let mut de = serde_json::Deserializer::from_str(event_json);
    match de.deserialize_map(EventTime) {
        Ok(ts) => {
            de.end().ok()?;
            ts
        }
        Err(err) if err.is_data() => {
            drop(de); // Release scratch space before the full parse.
            let value: Value = serde_json::from_str(event_json).ok()?;
            extract_metric_event_ts_from_value(&value)
        }
        Err(_) => None,
    }
}

fn extract_metric_event_ts_from_value(value: &Value) -> Option<u32> {
    value
        .get("t")
        .and_then(Value::as_u64)
        .filter(|ts| *ts <= u32::MAX as u64)
        .map(|ts| ts as u32)
}

fn extract_metric_event_metadata(event_json: &str) -> Option<MetricEventMetadata> {
    let value: Value = serde_json::from_str(event_json).ok()?;
    let event_ts = extract_metric_event_ts_from_value(&value)?;
    let event_kind = value
        .get("e")
        .and_then(Value::as_u64)
        .filter(|kind| *kind <= u16::MAX as u64)? as u16;

    let attrs = value.get("a").and_then(Value::as_object);
    let values = value.get("v").and_then(Value::as_object);

    Some(MetricEventMetadata {
        event_ts,
        event_kind,
        trace_id: sparse_object_string(attrs, attr_pos::TRACE_ID),
        session_id: sparse_object_string(attrs, attr_pos::SESSION_ID),
        parent_session_id: sparse_object_string(attrs, attr_pos::PARENT_SESSION_ID),
        tool: sparse_object_string(attrs, attr_pos::TOOL),
        external_session_id: sparse_object_string(attrs, attr_pos::EXTERNAL_SESSION_ID),
        external_parent_session_id: sparse_object_string(
            attrs,
            attr_pos::EXTERNAL_PARENT_SESSION_ID,
        ),
        external_event_id: event_specific_external_event_id(event_kind, values),
        external_parent_event_id: event_specific_external_parent_event_id(event_kind, values),
        external_tool_use_id: event_specific_external_tool_use_id(event_kind, values),
    })
}

fn sparse_object_string(object: Option<&Map<String, Value>>, pos: usize) -> Option<String> {
    object?
        .get(&pos.to_string())
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn event_specific_external_event_id(
    event_kind: u16,
    values: Option<&Map<String, Value>>,
) -> Option<String> {
    if event_kind == MetricEventId::SessionEvent as u16 {
        return sparse_object_string(values, session_event_pos::EXTERNAL_EVENT_ID);
    }
    if event_kind == MetricEventId::OtelTrace as u16 {
        return sparse_object_string(values, otel_trace_pos::EXTERNAL_EVENT_ID);
    }
    None
}

fn event_specific_external_parent_event_id(
    event_kind: u16,
    values: Option<&Map<String, Value>>,
) -> Option<String> {
    if event_kind == MetricEventId::SessionEvent as u16 {
        return sparse_object_string(values, session_event_pos::EXTERNAL_PARENT_EVENT_ID);
    }
    if event_kind == MetricEventId::OtelTrace as u16 {
        return sparse_object_string(values, otel_trace_pos::EXTERNAL_PARENT_EVENT_ID);
    }
    None
}

fn event_specific_external_tool_use_id(
    event_kind: u16,
    values: Option<&Map<String, Value>>,
) -> Option<String> {
    if event_kind == MetricEventId::Checkpoint as u16 {
        return sparse_object_string(values, checkpoint_pos::TOOL_USE_ID);
    }
    if event_kind == MetricEventId::SessionEvent as u16 {
        return sparse_object_string(values, session_event_pos::EXTERNAL_TOOL_USE_ID);
    }
    if event_kind == MetricEventId::OtelTrace as u16 {
        return sparse_object_string(values, otel_trace_pos::EXTERNAL_TOOL_USE_ID);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;
    use tempfile::TempDir;

    fn create_test_db() -> (MetricsDatabase, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("test-metrics.db");

        let conn = crate::sqlite::open_with_memory_limits(&db_path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();

        let mut db = MetricsDatabase::from_connection(conn);
        db.initialize_schema().unwrap();

        (db, temp_dir)
    }

    fn unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    fn days_ago(days: u64) -> u32 {
        seconds_ago(days * 24 * 3600)
    }

    fn seconds_ago(seconds: u64) -> u32 {
        unix_now().saturating_sub(seconds).min(u32::MAX as u64) as u32
    }

    fn event_json(ts: u32) -> String {
        format!(r#"{{"t":{ts},"e":1,"v":{{}},"a":{{}}}}"#)
    }

    fn event_json_with_repo(ts: u32, event_id: u16, repo: &str) -> String {
        format!(r#"{{"t":{ts},"e":{event_id},"v":{{}},"a":{{"1":"{repo}"}}}}"#)
    }

    fn pending_event_jsons(db: &MetricsDatabase) -> Vec<String> {
        let mut stmt = db
            .conn
            .prepare("SELECT event_json FROM metrics WHERE delivered_ts IS NULL ORDER BY id DESC")
            .unwrap();
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    }

    fn assert_metric_index_exists(db: &MetricsDatabase, index: &str) {
        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                params![index],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "missing index {index}");
    }

    fn assert_metric_index_missing(db: &MetricsDatabase, index: &str) {
        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                params![index],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "unexpected index {index}");
    }

    fn metric_metadata_rows(db: &MetricsDatabase) -> Vec<(Option<i64>, Option<i64>)> {
        let mut stmt = db
            .conn
            .prepare("SELECT event_ts, event_kind FROM metrics ORDER BY id ASC")
            .unwrap();
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    }

    #[derive(Debug, PartialEq, Eq)]
    struct MetricIdentifierRow {
        trace_id: Option<String>,
        session_id: Option<String>,
        parent_session_id: Option<String>,
        tool: Option<String>,
        external_session_id: Option<String>,
        external_parent_session_id: Option<String>,
        external_event_id: Option<String>,
        external_parent_event_id: Option<String>,
        external_tool_use_id: Option<String>,
    }

    fn metric_identifier_rows(db: &MetricsDatabase) -> Vec<MetricIdentifierRow> {
        let mut stmt = db
            .conn
            .prepare(
                "SELECT trace_id, session_id, parent_session_id, tool, \
                        external_session_id, external_parent_session_id, \
                        external_event_id, external_parent_event_id, external_tool_use_id \
                 FROM metrics ORDER BY id ASC",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok(MetricIdentifierRow {
                    trace_id: row.get(0)?,
                    session_id: row.get(1)?,
                    parent_session_id: row.get(2)?,
                    tool: row.get(3)?,
                    external_session_id: row.get(4)?,
                    external_parent_session_id: row.get(5)?,
                    external_event_id: row.get(6)?,
                    external_parent_event_id: row.get(7)?,
                    external_tool_use_id: row.get(8)?,
                })
            })
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    }

    fn event_json_with_all_common_metadata(ts: u32, event_kind: u16) -> String {
        format!(
            r#"{{
                "t":{ts},
                "e":{event_kind},
                "v":{{}},
                "a":{{
                    "20":"codex",
                    "23":"external-session-1",
                    "24":"session-1",
                    "25":"trace-1",
                    "26":"parent-session-1",
                    "27":"external-parent-session-1"
                }}
            }}"#
        )
    }

    #[test]
    fn test_initialize_schema() {
        let (db, _temp_dir) = create_test_db();

        // Verify metrics table exists
        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='metrics'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        // Verify schema_metadata exists with correct version
        let version: String = db
            .conn
            .query_row(
                "SELECT value FROM schema_metadata WHERE key = 'version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "5");

        for column in [
            "delivered_ts",
            "attempts",
            "last_sync_error",
            "last_sync_at",
            "next_retry_at",
            "processing_started_at",
            "event_ts",
            "event_kind",
            "trace_id",
            "session_id",
            "parent_session_id",
            "tool",
            "external_session_id",
            "external_parent_session_id",
            "external_event_id",
            "external_parent_event_id",
            "external_tool_use_id",
        ] {
            let column_count: i64 = db
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('metrics') WHERE name = ?1",
                    params![column],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(column_count, 1, "missing column {column}");
        }

        for index in [
            "metrics_retryable",
            "metrics_event_ts_kind",
            "metrics_session_kind_ts",
            "metrics_parent_session_kind_ts",
        ] {
            assert_metric_index_exists(&db, index);
        }
    }

    fn pragma_number(conn: &Connection, name: &str) -> i64 {
        conn.pragma_query_value(None, name, |r| r.get(0)).unwrap()
    }

    #[test]
    fn fresh_primary_reclaims_space_after_last_close() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("metrics-db");
        let closed = || {
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
            path.metadata().unwrap()
        };
        let read = || {
            MetricsDatabase::from_connection(
                crate::sqlite::open_with_flags_and_memory_limits(
                    &path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .unwrap(),
            )
        };

        let mut db = MetricsDatabase::open_primary(path.clone()).unwrap();
        let live = event_json(days_ago(2));
        assert_eq!(db.insert_events(std::slice::from_ref(&live)).unwrap(), [1]);
        let old = event_json(42) + &" ".repeat(128 * 1024);
        assert_eq!(db.insert_events(&[old]).unwrap(), [2]);
        let due = prune_state(&db).0 + MetricsDatabase::METRICS_PRUNE_INTERVAL_SECS;
        drop(db);
        let before = closed();

        let mut db = MetricsDatabase::open_primary(path.clone()).unwrap();
        let reader = read();
        let snapshot = reader.conn.unchecked_transaction().unwrap();
        assert_eq!(reader.count().unwrap(), 2);
        db.prune_old_metrics_at(due).unwrap();
        assert_eq!(prune_state(&db), (due, Some(42), vec![1]));
        assert_eq!(reader.count().unwrap(), 2);
        assert_eq!(path.metadata().unwrap().len(), before.len());
        let wal = dir.path().join("metrics-db-wal");
        assert!(wal.metadata().unwrap().len() > 0);
        snapshot.rollback().unwrap();
        drop(reader);
        drop(db);

        // The WAL can retain pages while readers are active. Measure before reopening.
        let after = closed();
        assert!(after.len() < before.len());
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            assert!(after.blocks() < before.blocks());
        }
        let db = read();
        assert_eq!(pragma_number(&db.conn, "auto_vacuum"), 1);
        assert_eq!(prune_state(&db), (due, Some(42), vec![1]));
        assert_eq!(pending_event_jsons(&db), [live]);
    }

    #[test]
    fn primary_preserves_an_existing_empty_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("metrics-db");
        let conn = crate::sqlite::open_with_memory_limits(&path).unwrap();
        let mode = pragma_number(&conn, "auto_vacuum");
        assert_eq!(pragma_number(&conn, "page_count"), 0);
        drop(conn);
        let db = MetricsDatabase::open_primary(path).unwrap();
        assert_eq!(pragma_number(&db.conn, "auto_vacuum"), mode);
    }

    #[test]
    fn fresh_primary_preserves_a_legacy_winner() {
        for mode in [0_i64, 2] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("metrics-db");
            let mut late = crate::sqlite::open_with_memory_limits(&path).unwrap();
            let peer = crate::sqlite::open_with_memory_limits(&path).unwrap();
            peer.pragma_update(None, "auto_vacuum", mode).unwrap();
            peer.pragma_update(None, "user_version", 1).unwrap();
            assert!(pragma_number(&peer, "page_count") > 0);

            // The peer committed a header but has not created any tables yet.
            late.busy_timeout(std::time::Duration::ZERO).unwrap();
            MetricsDatabase::request_fresh_auto_vacuum(&mut late).unwrap();
            assert_eq!(pragma_number(&late, "auto_vacuum"), mode);
            peer.execute_batch(MIGRATIONS[0]).unwrap();
            peer.execute("INSERT INTO metrics VALUES (41, '{}')", [])
                .unwrap();
            drop(peer);

            let mut writer = MetricsDatabase::initialize_primary(late, false).unwrap();
            writer.prune_old_metrics_at(1).unwrap();
            writer.conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            let db = MetricsDatabase::open_primary(path).unwrap();
            assert_eq!(pragma_number(&db.conn, "auto_vacuum"), mode);
            assert_eq!(prune_state(&db), (1, None, vec![41]));
            assert_eq!(pending_event_jsons(&db), ["{}"]);
            writer.conn.execute_batch("ROLLBACK").unwrap();
        }
    }

    #[test]
    fn fresh_primary_skips_busy_reclaim() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("metrics-db");
        let mut conn = crate::sqlite::open_with_memory_limits(&path).unwrap();
        let peer = crate::sqlite::open_with_memory_limits(&path).unwrap();
        let original_mode = pragma_number(&conn, "auto_vacuum");
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        peer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        MetricsDatabase::request_fresh_auto_vacuum(&mut conn).unwrap();
        assert!(conn.is_autocommit());
        peer.execute_batch("ROLLBACK").unwrap();
        assert_eq!(pragma_number(&conn, "busy_timeout"), 0);
        drop(peer);
        let mut db = MetricsDatabase::initialize_primary(conn, false).unwrap();
        assert_eq!(
            pragma_number(&db.conn, "busy_timeout"),
            crate::sqlite::BUSY_TIMEOUT.as_millis() as i64
        );
        let event = event_json(days_ago(1));
        assert_eq!(db.insert_events(std::slice::from_ref(&event)).unwrap(), [1]);
        drop(db);
        let db = MetricsDatabase::open_primary(path).unwrap();
        assert_eq!(pragma_number(&db.conn, "auto_vacuum"), original_mode);
        assert_eq!(pending_event_jsons(&db), [event]);
    }

    #[test]
    fn fresh_primary_refuses_orphan_sidecars() {
        for suffix in ["-wal", "-shm", "-journal"] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("metrics-db");
            let orphan = dir.path().join(format!("metrics-db{suffix}"));
            std::fs::write(&orphan, b"orphan").unwrap();
            assert!(MetricsDatabase::open_primary(path.clone()).is_err());
            assert!(!path.try_exists().unwrap());
            assert_eq!(std::fs::read(orphan).unwrap().as_slice(), b"orphan");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    fn assert_primary_wal(db: &MetricsDatabase) {
        assert!(!db.is_fallback);
        let mode: String = db
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let version: String = db
            .conn
            .query_row(METADATA_VALUE_SQL, ["version"], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION.to_string());
    }

    #[test]
    fn fresh_primary_keeps_both_concurrent_first_saves() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("metrics-db");
        let start = std::sync::Barrier::new(2);
        let save = |days| {
            start.wait();
            let mut db = MetricsDatabase::open_primary(path.clone()).unwrap();
            let event = event_json(days_ago(days));
            let ids = db.insert_events(std::slice::from_ref(&event)).unwrap();
            assert_primary_wal(&db);
            (ids[0], event)
        };
        let mut saved = std::thread::scope(|scope| {
            let peer = scope.spawn(|| save(1));
            [save(0), peer.join().unwrap()]
        });
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        saved.sort_unstable_by_key(|row| row.0);
        let [(a, first), (b, second)] = saved;
        assert_eq!([a, b], [1, 2]);
        let db = MetricsDatabase::open_primary(path).unwrap();
        assert_primary_wal(&db);
        assert_eq!(prune_state(&db).2, [a, b]);
        assert_eq!(pending_event_jsons(&db), [second, first]);
    }

    #[test]
    fn fresh_primary_defers_a_busy_wal_upgrade() {
        for peer_wins in [false, true] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("metrics-db");
            let conn = crate::sqlite::open_with_memory_limits(&path).unwrap();
            conn.pragma_update(None, "user_version", 17).unwrap();
            conn.busy_timeout(std::time::Duration::ZERO).unwrap();
            assert!(MetricsDatabase::empty_schema(&conn).unwrap());

            let peer = crate::sqlite::open_with_memory_limits(&path).unwrap();
            peer.execute_batch("BEGIN IMMEDIATE").unwrap();
            let wal = conn.execute_batch("PRAGMA journal_mode=WAL;");
            assert_eq!(
                wal.as_ref().unwrap_err().sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            peer.execute_batch("ROLLBACK").unwrap();
            drop(peer);

            let winner = peer_wins.then(|| {
                let mut db = MetricsDatabase::open_primary(path.clone()).unwrap();
                assert_eq!(db.insert_events(&["{}".into()]).unwrap(), [1]);
                db.conn.execute_batch("BEGIN IMMEDIATE").unwrap();
                db
            });
            let db = MetricsDatabase::from_connection(conn);
            let start = std::time::Instant::now();
            let created = db.bootstrap_primary(wal, true, start).unwrap();
            let elapsed = start.elapsed();
            assert_eq!(created, !peer_wins);
            assert!(db.conn.is_autocommit());
            assert_primary_wal(&db);
            let header: i64 = db
                .conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(header, 17);
            if let Some(winner) = winner {
                eprintln!("peer_won_bootstrap_ns={}", elapsed.as_nanos());
                assert_eq!(prune_state(&db).2, [1]);
                assert_eq!(pending_event_jsons(&db), ["{}"]);
                winner.conn.execute_batch("ROLLBACK").unwrap();
            } else {
                assert_eq!(db.count().unwrap(), 0);
            }
        }
    }

    #[test]
    fn fresh_primary_finishes_wal_after_peer_commits_schema() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("metrics-db");
        let conn = crate::sqlite::open_with_memory_limits(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA user_version=17;")
            .unwrap();
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let was_empty = MetricsDatabase::empty_schema(&conn).unwrap();
        assert!(was_empty);

        let peer = crate::sqlite::open_with_memory_limits(&path).unwrap();
        let peer = MetricsDatabase::from_connection(peer);
        let tx = peer.conn.unchecked_transaction().unwrap();
        peer.migrate_schema(Some(&tx)).unwrap();
        let wal = conn.execute_batch("PRAGMA journal_mode=WAL;");
        assert_eq!(
            wal.as_ref().unwrap_err().sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        tx.commit().unwrap();

        let mode: String = peer
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
        let mut db = MetricsDatabase::from_connection(conn);
        // Model a partially spent WAL allowance without a sleep.
        let allowance = crate::sqlite::BUSY_TIMEOUT;
        let started = std::time::Instant::now() - allowance / 2;
        assert!(!db.bootstrap_primary(wal, was_empty, started).unwrap());
        let milliseconds: u64 = db
            .conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        let lower = allowance.saturating_sub(started.elapsed()).as_millis();
        assert!((lower..=(allowance / 2).as_millis()).contains(&u128::from(milliseconds)));
        assert_primary_wal(&db);
        assert_eq!(db.insert_events(&["{}".into()]).unwrap(), [1]);
        assert_eq!(pending_event_jsons(&peer), ["{}"]);
    }

    #[test]
    fn fresh_primary_verifies_a_competing_wal_switch() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("metrics-db");
        let conn = crate::sqlite::open_with_memory_limits(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=DELETE;").unwrap();
        let mut db = MetricsDatabase::from_connection(conn);
        db.initialize_schema().unwrap();
        let peer = crate::sqlite::open_with_memory_limits(&path).unwrap();

        // Force BUSY at the switch after schema creation, without racing threads.
        peer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        db.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        let blocked = Some(rusqlite::ErrorCode::DatabaseBusy);
        let busy = db
            .conn
            .execute_batch("PRAGMA journal_mode=WAL;")
            .unwrap_err();
        assert_eq!(busy.sqlite_error_code(), blocked);
        peer.execute_batch("ROLLBACK;").unwrap();
        let busy = MetricsDatabase::confirm_peer_wal(&db.conn, busy).unwrap_err();
        assert_eq!(busy.sqlite_error_code(), blocked);

        // The same error is harmless only once the peer has committed WAL.
        peer.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;")
            .unwrap();
        MetricsDatabase::confirm_peer_wal(&db.conn, busy).unwrap();
        assert_primary_wal(&db);
        peer.execute_batch("ROLLBACK;").unwrap();
        assert_eq!(db.insert_events(&["{}".into()]).unwrap(), [1]);
        drop((peer, db));
        let db = MetricsDatabase::open_primary(path).unwrap();
        assert_primary_wal(&db);
        assert_eq!(prune_state(&db).2, [1]);
        assert_eq!(pending_event_jsons(&db), ["{}"]);
    }

    #[test]
    fn primary_opens_while_existing_peer_holds_writer() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("metrics-db");
        let mut peer = MetricsDatabase::open_primary(path.clone()).unwrap();
        let event = event_json(days_ago(1));
        assert_eq!(
            peer.insert_events(std::slice::from_ref(&event)).unwrap(),
            [1]
        );
        peer.conn
            .execute_batch("BEGIN IMMEDIATE; UPDATE metrics SET delivered_ts = 1 WHERE id = 1;")
            .unwrap();
        let start = std::time::Instant::now();
        let db = MetricsDatabase::open_primary(path).unwrap();
        let elapsed = start.elapsed();
        assert_primary_wal(&db);
        assert_eq!(prune_state(&db).2, [1]);
        assert_eq!(pending_event_jsons(&db), [event]);
        for conn in [&peer.conn, &db.conn] {
            let timeout: i64 = conn
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .unwrap();
            assert_eq!(timeout, crate::sqlite::BUSY_TIMEOUT.as_millis() as i64);
        }
        peer.conn.execute_batch("ROLLBACK").unwrap();
        eprintln!("existing_locked_open_ns={}", elapsed.as_nanos());
    }

    #[test]
    fn fresh_primary_keeps_both_saves_after_a_slow_writer() {
        check_first_saves(
            "PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;",
            MetricsDatabase::open_primary,
        );
    }

    #[test]
    fn fresh_primary_keeps_both_saves_after_a_short_reader() {
        // The catalog read below holds SHARED until the explicit rollback.
        check_first_saves(
            "PRAGMA journal_mode=DELETE; PRAGMA user_version=17; BEGIN;",
            MetricsDatabase::open_primary,
        );
    }

    #[test]
    fn fresh_primary_keeps_both_saves_after_a_suspension() {
        check_first_saves("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;", |path| {
            let conn = crate::sqlite::open_with_memory_limits(path)?;
            let db = MetricsDatabase::from_connection(conn);
            let wal = db.conn.execute_batch("PRAGMA journal_mode=WAL;");
            assert!(wal.is_ok());
            // WAL succeeded. Model a pause before the first schema write.
            let timeout = crate::sqlite::BUSY_TIMEOUT;
            let started = std::time::Instant::now() - timeout;
            assert!(db.bootstrap_primary(wal, true, started)?);
            // Check the allowance even if this thread ran after the peer released.
            let ms: u64 = db
                .conn
                .pragma_query_value(None, "busy_timeout", |r| r.get(0))?;
            assert_eq!(u128::from(ms), timeout.as_millis());
            Ok(db)
        });
    }

    fn check_first_saves(setup: &str, open: fn(PathBuf) -> Result<MetricsDatabase, GitAiError>) {
        use std::sync::mpsc::{RecvTimeoutError, channel};

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("metrics-db");
        let peer = crate::sqlite::open_with_memory_limits(&path).unwrap();
        peer.execute_batch(setup).unwrap();
        assert!(MetricsDatabase::empty_schema(&peer).unwrap());

        let (opened, wait) = channel();
        let start = std::sync::Barrier::new(2);
        let first = event_json(days_ago(1));
        let mut db = std::thread::scope(|scope| {
            let save = scope.spawn(|| {
                start.wait();
                let primary = open(path.clone());
                opened.send(()).unwrap();
                let mut db = primary.unwrap();
                assert_primary_wal(&db);
                assert_eq!(db.insert_events(std::slice::from_ref(&first)).unwrap(), [1]);
                db
            });
            start.wait();
            let early = wait.recv_timeout(std::time::Duration::from_millis(120));
            peer.execute_batch("ROLLBACK").unwrap();
            assert_eq!(early, Err(RecvTimeoutError::Timeout));
            save.join().unwrap()
        });
        let second = event_json(days_ago(0));
        assert_eq!(
            db.insert_events(std::slice::from_ref(&second)).unwrap(),
            [2]
        );
        drop(db);
        drop(peer);

        let conn = crate::sqlite::open_with_flags_and_memory_limits(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let db = MetricsDatabase::from_connection(conn);
        assert_primary_wal(&db);
        assert_eq!(prune_state(&db).2, [1, 2]);
        assert_eq!(pending_event_jsons(&db), [second, first]);
    }

    #[test]
    fn test_fallback_database_initializes_schema() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("fallback-metrics.db");
        let mut db = MetricsDatabase::new_fallback_at_path(&db_path).unwrap();

        db.insert_events(&[event_json(days_ago(1))]).unwrap();

        let count: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM metrics", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_initialize_schema_handles_preexisting_agent_usage_table() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("concurrent-init.db");
        let conn = crate::sqlite::open_with_memory_limits(&db_path).unwrap();

        // Simulate a partial migration state from a concurrent process:
        // schema version indicates agent_usage_throttle is missing, but it already exists.
        conn.execute_batch(
            r#"
            CREATE TABLE schema_metadata (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL
            );
            INSERT INTO schema_metadata (key, value) VALUES ('version', '1');
            CREATE TABLE metrics (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_json TEXT NOT NULL
            );
            CREATE TABLE agent_usage_throttle (
                tool TEXT PRIMARY KEY NOT NULL,
                agent_last_seen_at INTEGER NOT NULL,
                command_last_seen_at INTEGER NOT NULL
            );
            "#,
        )
        .unwrap();

        let mut db = MetricsDatabase::from_connection(conn);
        db.initialize_schema().unwrap();

        let version: String = db
            .conn
            .query_row(
                "SELECT value FROM schema_metadata WHERE key = 'version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "5");
    }

    #[test]
    fn test_migrates_version_2_to_row_level_retry_schema() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("v2.db");
        let conn = crate::sqlite::open_with_memory_limits(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE schema_metadata (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL
            );
            INSERT INTO schema_metadata (key, value) VALUES ('version', '2');
            CREATE TABLE metrics (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_json TEXT NOT NULL
            );
            INSERT INTO metrics (event_json) VALUES ('{"t":1,"e":1,"v":{},"a":{}}');
            CREATE TABLE agent_usage_throttle (
                prompt_id TEXT PRIMARY KEY,
                last_sent_ts INTEGER NOT NULL
            );
            "#,
        )
        .unwrap();

        let mut db = MetricsDatabase::from_connection(conn);
        db.initialize_schema().unwrap();

        let version: String = db
            .conn
            .query_row(
                "SELECT value FROM schema_metadata WHERE key = 'version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "5");
        assert_eq!(db.count().unwrap(), 1);
        assert_eq!(db.count_retryable().unwrap(), 1);
    }

    #[test]
    fn test_migrates_version_2_with_preexisting_retry_columns() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("v2-partial-retry.db");
        let conn = crate::sqlite::open_with_memory_limits(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE schema_metadata (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL
            );
            INSERT INTO schema_metadata (key, value) VALUES ('version', '2');
            CREATE TABLE metrics (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_json TEXT NOT NULL,
                delivered_ts INTEGER,
                attempts INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO metrics (event_json) VALUES ('{"t":1,"e":1,"v":{},"a":{}}');
            CREATE TABLE agent_usage_throttle (
                prompt_id TEXT PRIMARY KEY,
                last_sent_ts INTEGER NOT NULL
            );
            "#,
        )
        .unwrap();

        let mut db = MetricsDatabase::from_connection(conn);
        db.initialize_schema().unwrap();

        let version: String = db
            .conn
            .query_row(
                "SELECT value FROM schema_metadata WHERE key = 'version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "5");

        for column in [
            "delivered_ts",
            "attempts",
            "last_sync_error",
            "last_sync_at",
            "next_retry_at",
            "processing_started_at",
            "event_ts",
            "event_kind",
            "trace_id",
            "session_id",
            "parent_session_id",
            "tool",
            "external_session_id",
            "external_parent_session_id",
            "external_event_id",
            "external_parent_event_id",
            "external_tool_use_id",
        ] {
            assert!(db.column_exists("metrics", column).unwrap());
        }
        assert_eq!(db.count_retryable().unwrap(), 1);
    }

    #[test]
    fn test_migrates_version_3_to_event_metadata_schema_without_sync_backfill() {
        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("v3.db");
        let conn = crate::sqlite::open_with_memory_limits(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE schema_metadata (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL
            );
            INSERT INTO schema_metadata (key, value) VALUES ('version', '3');
            CREATE TABLE metrics (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                event_json TEXT NOT NULL,
                delivered_ts INTEGER,
                attempts INTEGER NOT NULL DEFAULT 0,
                last_sync_error TEXT,
                last_sync_at INTEGER,
                next_retry_at INTEGER NOT NULL DEFAULT 0,
                processing_started_at INTEGER
            );
            INSERT INTO metrics (event_json)
            VALUES ('{"t":1700000000,"e":4,"v":{},"a":{}}');
            CREATE TABLE agent_usage_throttle (
                prompt_id TEXT PRIMARY KEY,
                last_sent_ts INTEGER NOT NULL
            );
            "#,
        )
        .unwrap();

        let mut db = MetricsDatabase::from_connection(conn);
        db.initialize_schema().unwrap();

        let version: String = db
            .conn
            .query_row(
                "SELECT value FROM schema_metadata WHERE key = 'version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "5");
        assert!(db.column_exists("metrics", "event_ts").unwrap());
        assert!(db.column_exists("metrics", "event_kind").unwrap());
        for index in [
            "metrics_event_ts_kind",
            "metrics_session_kind_ts",
            "metrics_parent_session_kind_ts",
        ] {
            assert_metric_index_exists(&db, index);
        }
        assert_eq!(metric_metadata_rows(&db), vec![(None, None)]);
        assert_eq!(
            metric_identifier_rows(&db),
            vec![MetricIdentifierRow {
                trace_id: None,
                session_id: None,
                parent_session_id: None,
                tool: None,
                external_session_id: None,
                external_parent_session_id: None,
                external_event_id: None,
                external_parent_event_id: None,
                external_tool_use_id: None,
            }]
        );
    }

    #[test]
    fn test_migrates_version_4_to_retryable_only_index() {
        let (mut db, _temp_dir) = create_test_db();
        let ids = db.insert_events(&[event_json(days_ago(1))]).unwrap();
        db.conn
            .execute(
                "UPDATE metrics SET attempts = 6 WHERE id = ?1",
                params![ids[0]],
            )
            .unwrap();
        db.conn
            .execute_batch(
                r#"
                DROP INDEX metrics_retryable;
                CREATE INDEX metrics_pending_retry
                    ON metrics (delivered_ts, next_retry_at, id)
                    WHERE delivered_ts IS NULL;
                UPDATE schema_metadata SET value = '4' WHERE key = 'version';
                "#,
            )
            .unwrap();

        db.initialize_schema().unwrap();

        let version: String = db
            .conn
            .query_row(
                "SELECT value FROM schema_metadata WHERE key = 'version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "5");
        assert_metric_index_exists(&db, "metrics_retryable");
        assert_metric_index_missing(&db, "metrics_pending_retry");
        assert_eq!(db.count().unwrap(), 1);
        assert_eq!(db.status().unwrap().stopped_after_errors, 1);
    }

    #[test]
    fn test_insert_events() {
        let (mut db, _temp_dir) = create_test_db();
        let ts1 = days_ago(2);
        let ts2 = days_ago(1);

        let events = vec![
            format!(r#"{{"t":{ts1},"e":1,"v":{{"0":"abc123"}},"a":{{"0":"1.0.0"}}}}"#),
            format!(r#"{{"t":{ts2},"e":1,"v":{{"0":"def456"}},"a":{{"0":"1.0.0"}}}}"#),
        ];

        let ids = db.insert_events(&events).unwrap();

        let count = db.count().unwrap();
        assert_eq!(count, 2);
        assert_eq!(db.count_retryable().unwrap(), 2);
        assert_eq!(ids.len(), 2);
        assert_eq!(
            metric_metadata_rows(&db),
            vec![(Some(ts1 as i64), Some(1)), (Some(ts2 as i64), Some(1))]
        );
    }

    #[test]
    fn test_insert_events_populates_existing_common_metadata_from_attrs() {
        let (mut db, _temp_dir) = create_test_db();
        let event_ts = days_ago(1);
        db.insert_events(&[event_json_with_all_common_metadata(event_ts, 5)])
            .unwrap();

        let row: (Option<i64>, Option<i64>) = db
            .conn
            .query_row("SELECT event_ts, event_kind FROM metrics", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(row, (Some(event_ts as i64), Some(5)));
        assert_eq!(
            metric_identifier_rows(&db),
            vec![MetricIdentifierRow {
                trace_id: Some("trace-1".to_string()),
                session_id: Some("session-1".to_string()),
                parent_session_id: Some("parent-session-1".to_string()),
                tool: Some("codex".to_string()),
                external_session_id: Some("external-session-1".to_string()),
                external_parent_session_id: Some("external-parent-session-1".to_string()),
                external_event_id: None,
                external_parent_event_id: None,
                external_tool_use_id: None,
            }]
        );
    }

    #[test]
    fn test_insert_events_with_delivered_ts_populates_event_metadata() {
        let (mut db, _temp_dir) = create_test_db();
        let delivered_ts = unix_now();
        let event_ts = days_ago(1);
        db.insert_events_with_delivered_ts(
            &[event_json_with_all_common_metadata(event_ts, 6)],
            Some(delivered_ts),
        )
        .unwrap();

        let row: (Option<i64>, Option<i64>, Option<i64>, Option<String>) = db
            .conn
            .query_row(
                "SELECT event_ts, event_kind, delivered_ts, trace_id FROM metrics",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                Some(event_ts as i64),
                Some(6),
                Some(delivered_ts as i64),
                Some("trace-1".to_string())
            )
        );
    }

    #[test]
    fn test_insert_events_populates_event_specific_external_ids() {
        let (mut db, _temp_dir) = create_test_db();
        let session_event_ts = days_ago(2);
        let otel_trace_ts = days_ago(1);
        let checkpoint_ts = unix_now().min(u32::MAX as u64) as u32;
        let events = vec![
            format!(
                r#"{{
                    "t":{session_event_ts},
                    "e":5,
                    "v":{{"1":"legacy-event","2":"legacy-parent","3":"legacy-tool"}},
                    "a":{{"24":"session-from-attrs"}}
                }}"#
            ),
            format!(
                r#"{{
                    "t":{otel_trace_ts},
                    "e":6,
                    "v":{{"1":"otel-event","2":"otel-parent","3":"otel-tool"}},
                    "a":{{"25":"trace-from-attrs"}}
                }}"#
            ),
            format!(
                r#"{{
                    "t":{checkpoint_ts},
                    "e":4,
                    "v":{{"7":"checkpoint-tool-use"}},
                    "a":{{"20":"claude-code"}}
                }}"#
            ),
        ];

        db.insert_events(&events).unwrap();

        assert_eq!(
            metric_identifier_rows(&db),
            vec![
                MetricIdentifierRow {
                    trace_id: None,
                    session_id: Some("session-from-attrs".to_string()),
                    parent_session_id: None,
                    tool: None,
                    external_session_id: None,
                    external_parent_session_id: None,
                    external_event_id: Some("legacy-event".to_string()),
                    external_parent_event_id: Some("legacy-parent".to_string()),
                    external_tool_use_id: Some("legacy-tool".to_string()),
                },
                MetricIdentifierRow {
                    trace_id: Some("trace-from-attrs".to_string()),
                    session_id: None,
                    parent_session_id: None,
                    tool: None,
                    external_session_id: None,
                    external_parent_session_id: None,
                    external_event_id: Some("otel-event".to_string()),
                    external_parent_event_id: Some("otel-parent".to_string()),
                    external_tool_use_id: Some("otel-tool".to_string()),
                },
                MetricIdentifierRow {
                    trace_id: None,
                    session_id: None,
                    parent_session_id: None,
                    tool: Some("claude-code".to_string()),
                    external_session_id: None,
                    external_parent_session_id: None,
                    external_event_id: None,
                    external_parent_event_id: None,
                    external_tool_use_id: Some("checkpoint-tool-use".to_string()),
                },
            ]
        );
    }

    fn session_event_json(
        ts: u32,
        session_id: &str,
        external_session_id: &str,
        tool: &str,
        repo_url: Option<&str>,
    ) -> String {
        let repo_attr = repo_url
            .map(|url| format!(r#","{}":"{}""#, attr_pos::REPO_URL, url))
            .unwrap_or_default();
        format!(
            r#"{{
                "t":{ts},
                "e":5,
                "v":{{"0":{{"type":"assistant"}},"1":"event-{session_id}","3":"tool-use-{session_id}"}},
                "a":{{
                    "20":"{tool}",
                    "21":"gpt-5",
                    "23":"{external_session_id}",
                    "24":"{session_id}",
                    "25":"trace-{session_id}"
                    {repo_attr}
                }}
            }}"#
        )
    }

    #[test]
    fn test_session_event_candidates_near_timestamps_filters_kind_and_window() {
        let (mut db, _temp_dir) = create_test_db();
        let base_ts = seconds_ago(60);
        let events = vec![
            session_event_json(
                base_ts,
                "session-near",
                "external-near",
                "codex",
                Some("https://github.com/acme/repo"),
            ),
            session_event_json(
                base_ts + 10,
                "session-far",
                "external-far",
                "codex",
                Some("https://github.com/acme/repo"),
            ),
            format!(
                r#"{{
                    "t":{base_ts},
                    "e":4,
                    "v":{{"7":"checkpoint-tool-use"}},
                    "a":{{"20":"codex","23":"external-checkpoint","24":"session-checkpoint"}}
                }}"#
            ),
        ];
        db.insert_events(&events).unwrap();

        let timestamp_ns = (base_ts as u128 * 1_000_000_000) + 500_000_000;
        let candidates = db
            .session_event_candidates_near_timestamps(&[timestamp_ns], 3_000_000_000)
            .unwrap();

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].event_ts, base_ts);
        assert_eq!(candidates[0].session_id, "session-near");
        assert_eq!(candidates[0].external_session_id, "external-near");
    }

    #[test]
    fn test_session_event_candidates_treat_event_ts_as_second_bucket() {
        let (mut db, _temp_dir) = create_test_db();
        let base_ts = seconds_ago(60);
        db.insert_events(&[session_event_json(
            base_ts,
            "session-bucket",
            "external-bucket",
            "codex",
            Some("https://github.com/acme/repo"),
        )])
        .unwrap();

        let timestamp_ns = base_ts as u128 * NS_PER_SECOND + 3_500_000_000;
        let candidates = db
            .session_event_candidates_near_timestamps(&[timestamp_ns], 3_000_000_000)
            .unwrap();

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].session_id, "session-bucket");
    }

    #[test]
    fn test_session_event_candidates_parse_required_and_optional_metadata() {
        let (mut db, _temp_dir) = create_test_db();
        let ts = seconds_ago(30);
        db.insert_events(&[
            session_event_json(
                ts,
                "session-complete",
                "external-complete",
                "claude-code",
                Some("https://github.com/acme/repo"),
            ),
            format!(
                r#"{{
                    "t":{ts},
                    "e":5,
                    "v":{{"0":{{"type":"assistant"}}}},
                    "a":{{"20":"codex","24":"missing-external-session"}}
                }}"#
            ),
        ])
        .unwrap();

        let timestamp_ns = ts as u128 * 1_000_000_000;
        let candidates = db
            .session_event_candidates_near_timestamps(&[timestamp_ns], 3_000_000_000)
            .unwrap();

        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.session_id, "session-complete");
        assert_eq!(
            candidate.trace_id.as_deref(),
            Some("trace-session-complete")
        );
        assert_eq!(candidate.tool, "claude-code");
        assert_eq!(candidate.model.as_deref(), Some("gpt-5"));
        assert_eq!(candidate.external_session_id, "external-complete");
        assert_eq!(
            candidate.external_tool_use_id.as_deref(),
            Some("tool-use-session-complete")
        );
        assert_eq!(
            candidate.repo_url.as_deref(),
            Some("https://github.com/acme/repo")
        );
    }

    #[test]
    fn test_insert_events_leaves_event_metadata_null_for_invalid_json() {
        let (mut db, _temp_dir) = create_test_db();
        let recent_event_ts = days_ago(1);
        let events = vec![
            "not-json".to_string(),
            format!(r#"{{"t":{recent_event_ts},"v":{{}},"a":{{}}}}"#),
            format!(r#"{{"t":{recent_event_ts},"e":null,"v":{{}},"a":{{}}}}"#),
        ];

        db.insert_events(&events).unwrap();

        assert_eq!(
            metric_metadata_rows(&db),
            vec![(None, None), (None, None), (None, None)]
        );
        assert_eq!(
            metric_identifier_rows(&db),
            vec![
                MetricIdentifierRow {
                    trace_id: None,
                    session_id: None,
                    parent_session_id: None,
                    tool: None,
                    external_session_id: None,
                    external_parent_session_id: None,
                    external_event_id: None,
                    external_parent_event_id: None,
                    external_tool_use_id: None,
                },
                MetricIdentifierRow {
                    trace_id: None,
                    session_id: None,
                    parent_session_id: None,
                    tool: None,
                    external_session_id: None,
                    external_parent_session_id: None,
                    external_event_id: None,
                    external_parent_event_id: None,
                    external_tool_use_id: None,
                },
                MetricIdentifierRow {
                    trace_id: None,
                    session_id: None,
                    parent_session_id: None,
                    tool: None,
                    external_session_id: None,
                    external_parent_session_id: None,
                    external_event_id: None,
                    external_parent_event_id: None,
                    external_tool_use_id: None,
                },
            ]
        );
        assert_eq!(db.count().unwrap(), 3);
    }

    #[test]
    fn test_backfill_event_metadata_batch_updates_valid_legacy_rows_only() {
        let (mut db, _temp_dir) = create_test_db();
        let ts1 = days_ago(3);
        let ts2 = days_ago(2);
        db.conn
            .execute(
                "INSERT INTO metrics (event_json) VALUES (?1), (?2), (?3)",
                params![
                    event_json_with_all_common_metadata(ts1, 1),
                    format!(
                        r#"{{"t":{ts2},"e":5,"v":{{"1":"legacy-event","2":"legacy-parent","3":"legacy-tool"}},"a":{{"1":"https://github.com/acme/project"}}}}"#
                    ),
                    "not-json",
                ],
            )
            .unwrap();

        let summary = db.backfill_event_metadata_batch(100).unwrap();

        assert_eq!(summary.scanned, 3);
        assert_eq!(summary.updated, 2);
        assert_eq!(
            metric_metadata_rows(&db),
            vec![
                (Some(ts1 as i64), Some(1)),
                (Some(ts2 as i64), Some(5)),
                (None, None),
            ]
        );
        assert_eq!(
            metric_identifier_rows(&db),
            vec![
                MetricIdentifierRow {
                    trace_id: Some("trace-1".to_string()),
                    session_id: Some("session-1".to_string()),
                    parent_session_id: Some("parent-session-1".to_string()),
                    tool: Some("codex".to_string()),
                    external_session_id: Some("external-session-1".to_string()),
                    external_parent_session_id: Some("external-parent-session-1".to_string()),
                    external_event_id: None,
                    external_parent_event_id: None,
                    external_tool_use_id: None,
                },
                MetricIdentifierRow {
                    trace_id: None,
                    session_id: None,
                    parent_session_id: None,
                    tool: None,
                    external_session_id: None,
                    external_parent_session_id: None,
                    external_event_id: Some("legacy-event".to_string()),
                    external_parent_event_id: Some("legacy-parent".to_string()),
                    external_tool_use_id: Some("legacy-tool".to_string()),
                },
                MetricIdentifierRow {
                    trace_id: None,
                    session_id: None,
                    parent_session_id: None,
                    tool: None,
                    external_session_id: None,
                    external_parent_session_id: None,
                    external_event_id: None,
                    external_parent_event_id: None,
                    external_tool_use_id: None,
                },
            ]
        );
    }

    #[test]
    fn test_backfill_event_metadata_batch_after_advances_cursor() {
        let (mut db, _temp_dir) = create_test_db();
        let ts1 = days_ago(3);
        let ts2 = days_ago(2);
        let ts3 = days_ago(1);
        db.conn
            .execute(
                "INSERT INTO metrics (event_json) VALUES (?1), (?2), (?3)",
                params![event_json(ts1), event_json(ts2), event_json(ts3)],
            )
            .unwrap();

        let (first_summary, first_last_id) = db.backfill_event_metadata_batch_after(0, 2).unwrap();

        assert_eq!(
            first_summary,
            MetricMetadataBackfillSummary {
                scanned: 2,
                updated: 2,
            }
        );
        assert_eq!(
            metric_metadata_rows(&db),
            vec![
                (Some(ts1 as i64), Some(1)),
                (Some(ts2 as i64), Some(1)),
                (None, None),
            ]
        );

        let first_last_id = first_last_id.unwrap();
        let (second_summary, second_last_id) = db
            .backfill_event_metadata_batch_after(first_last_id, 2)
            .unwrap();

        assert_eq!(
            second_summary,
            MetricMetadataBackfillSummary {
                scanned: 1,
                updated: 1,
            }
        );
        assert!(second_last_id.is_some_and(|id| id > first_last_id));
        assert_eq!(
            metric_metadata_rows(&db),
            vec![
                (Some(ts1 as i64), Some(1)),
                (Some(ts2 as i64), Some(1)),
                (Some(ts3 as i64), Some(1)),
            ]
        );

        let (empty_summary, empty_last_id) = db
            .backfill_event_metadata_batch_after(second_last_id.unwrap(), 2)
            .unwrap();
        assert_eq!(empty_summary, MetricMetadataBackfillSummary::default());
        assert_eq!(empty_last_id, None);
    }

    #[test]
    fn test_backfill_event_metadata_batch_once_marks_completion() {
        let (mut db, temp_dir) = create_test_db();
        db.conn
            .execute(
                "INSERT INTO metrics (event_json) VALUES (?1), (?2)",
                params![event_json(days_ago(2)), event_json(days_ago(1))],
            )
            .unwrap();

        let (first_summary, last_id) = db.backfill_event_metadata_batch_once(0, 1).unwrap();
        assert_eq!(first_summary.scanned, 1);
        assert!(!db.event_metadata_backfill_completed().unwrap());

        let (second_summary, _) = db
            .backfill_event_metadata_batch_once(last_id.unwrap(), 2)
            .unwrap();
        assert_eq!(second_summary.scanned, 1);
        assert!(db.event_metadata_backfill_completed().unwrap());

        drop(db);
        let conn = crate::sqlite::open_with_memory_limits(temp_dir.path().join("test-metrics.db"))
            .unwrap();
        let mut db = MetricsDatabase::from_connection(conn);
        db.initialize_schema().unwrap();
        assert!(db.event_metadata_backfill_completed().unwrap());

        db.conn
            .execute(
                "INSERT INTO metrics (event_json) VALUES (?1)",
                params![event_json(days_ago(0))],
            )
            .unwrap();
        let inserted_after_completion = db.conn.last_insert_rowid();

        let skipped = db.backfill_event_metadata_batch_once(0, 100).unwrap();
        assert_eq!(skipped, (MetricMetadataBackfillSummary::default(), None));
        assert_eq!(
            db.conn
                .query_row(
                    "SELECT event_ts FROM metrics WHERE id = ?1",
                    params![inserted_after_completion],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .unwrap(),
            None
        );
    }

    #[test]
    fn test_dequeue_pending_batch_locks_rows() {
        let (mut db, _temp_dir) = create_test_db();
        let events = vec![event_json(days_ago(2)), event_json(days_ago(1))];
        db.insert_events(&events).unwrap();

        let batch = db.dequeue_pending_batch(1).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(db.count().unwrap(), 2);
        assert_eq!(db.count_retryable().unwrap(), 1);

        db.mark_records_delivered(&[batch[0].id], unix_now())
            .unwrap();
        assert_eq!(db.count().unwrap(), 1);
        assert_eq!(db.count_retryable().unwrap(), 1);
    }

    #[test]
    fn test_dequeue_pending_batch_prefers_newest_retryable_rows() {
        let (mut db, _temp_dir) = create_test_db();
        let oldest_ts = days_ago(3);
        let middle_ts = days_ago(2);
        let newest_ts = days_ago(1);
        db.insert_events(&[
            event_json(oldest_ts),
            event_json(middle_ts),
            event_json(newest_ts),
        ])
        .unwrap();

        let batch = db.dequeue_pending_batch(2).unwrap();
        assert_eq!(batch.len(), 2);
        assert!(batch[0].id > batch[1].id);
        assert!(batch[0].event_json.contains(&format!("\"t\":{newest_ts}")));
        assert!(batch[1].event_json.contains(&format!("\"t\":{middle_ts}")));
    }

    #[test]
    fn test_retryable_query_work_is_independent_of_exhausted_history() {
        let (db, _temp_dir) = create_test_db();
        let now = unix_now() as i64;

        db.conn
            .execute(
                "INSERT INTO metrics (event_json, next_retry_at) VALUES (?1, 0)",
                params![event_json(days_ago(1))],
            )
            .unwrap();
        db.conn
            .execute(
                r#"
                WITH RECURSIVE exhausted(n) AS (
                    VALUES(1)
                    UNION ALL
                    SELECT n + 1 FROM exhausted WHERE n < 20000
                )
                INSERT INTO metrics (event_json, attempts, next_retry_at)
                SELECT '{"t":1,"e":1,"v":{},"a":{}}', 6, 0 FROM exhausted
                "#,
                [],
            )
            .unwrap();

        let mut stmt = db.conn.prepare(RETRYABLE_METRIC_IDS_SQL).unwrap();
        let ids = stmt
            .query_map(params![now, 100], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        assert_eq!(ids, vec![1]);
        assert_eq!(stmt.get_status(StatementStatus::FullscanStep), 0);
        assert_eq!(stmt.get_status(StatementStatus::Sort), 0);
        assert!(
            stmt.get_status(StatementStatus::VmStep) < 1_000,
            "retryable lookup must not scale with exhausted history"
        );
    }

    #[test]
    fn test_failed_records_do_not_block_unfailed_retryable_rows() {
        let (mut db, _temp_dir) = create_test_db();
        db.insert_events(&[event_json(days_ago(2)), event_json(days_ago(1))])
            .unwrap();

        let batch = db.dequeue_pending_batch(1).unwrap();
        let failed_id = batch[0].id;
        let failed_at = unix_now();
        db.mark_records_failed(&[failed_id], "upload failed", failed_at)
            .unwrap();

        assert_eq!(db.count().unwrap(), 2);
        assert_eq!(db.count_retryable().unwrap(), 1);

        let retryable_batch = db.dequeue_pending_batch(10).unwrap();
        assert_eq!(retryable_batch.len(), 1);
        assert_ne!(retryable_batch[0].id, failed_id);

        let (attempts, next_retry_at): (i64, i64) = db
            .conn
            .query_row(
                "SELECT attempts, next_retry_at FROM metrics WHERE id = ?1",
                params![failed_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(attempts, 1);
        assert!(next_retry_at > failed_at as i64);
    }

    #[test]
    fn test_dequeue_releases_stale_processing_locks() {
        let (mut db, _temp_dir) = create_test_db();
        db.insert_events(&[event_json(days_ago(1))]).unwrap();

        let first_batch = db.dequeue_pending_batch(1).unwrap();
        assert_eq!(first_batch.len(), 1);
        assert_eq!(db.count_retryable().unwrap(), 0);

        let stale_started_at = unix_now().saturating_sub(METRIC_PROCESSING_LOCK_TIMEOUT_SECS + 1);
        db.conn
            .execute(
                "UPDATE metrics SET processing_started_at = ?1 WHERE id = ?2",
                params![stale_started_at as i64, first_batch[0].id],
            )
            .unwrap();

        let second_batch = db.dequeue_pending_batch(1).unwrap();
        assert_eq!(second_batch.len(), 1);
        assert_eq!(second_batch[0].id, first_batch[0].id);
    }

    #[test]
    fn test_max_attempts_are_not_retryable() {
        let (mut db, _temp_dir) = create_test_db();
        let ids = db.insert_events(&[event_json(days_ago(1))]).unwrap();
        db.conn
            .execute(
                "UPDATE metrics SET attempts = ?1 WHERE id = ?2",
                params![MAX_METRIC_UPLOAD_ATTEMPTS as i64, ids[0]],
            )
            .unwrap();

        assert_eq!(db.count().unwrap(), 1);
        assert_eq!(db.count_retryable().unwrap(), 0);
        assert!(db.dequeue_pending_batch(1).unwrap().is_empty());
    }

    #[test]
    fn test_status_counts_delivery_buckets() {
        let (mut db, _temp_dir) = create_test_db();
        let now = unix_now();

        let delivered_ids = db
            .insert_events_with_delivered_ts(&[event_json(days_ago(5))], Some(now))
            .unwrap();
        let delivered_id = delivered_ids[0];
        let ids = db
            .insert_events(&[
                event_json(days_ago(4)),
                event_json(days_ago(3)),
                event_json(days_ago(2)),
                event_json(days_ago(1)),
            ])
            .unwrap();
        let pending_id = ids[0];
        let waiting_id = ids[1];
        let processing_id = ids[2];
        let stopped_id = ids[3];

        db.conn
            .execute(
                "UPDATE metrics \
                 SET last_sync_error = ?1, last_sync_at = ?2 \
                 WHERE id = ?3",
                params![
                    "delivered retry recovered",
                    now.saturating_add(60) as i64,
                    delivered_id
                ],
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE metrics \
                 SET attempts = 1, last_sync_error = ?1, last_sync_at = ?2, next_retry_at = ?3 \
                 WHERE id = ?4",
                params![
                    "temporary outage",
                    now.saturating_sub(10) as i64,
                    now.saturating_add(600) as i64,
                    waiting_id
                ],
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE metrics SET processing_started_at = ?1 WHERE id = ?2",
                params![now as i64, processing_id],
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE metrics \
                 SET attempts = ?1, last_sync_error = ?2, last_sync_at = ?3, next_retry_at = ?3 \
                 WHERE id = ?4",
                params![
                    MAX_METRIC_UPLOAD_ATTEMPTS as i64,
                    "validation failed",
                    now as i64,
                    stopped_id
                ],
            )
            .unwrap();

        assert_ne!(pending_id, waiting_id);
        let status = db.status().unwrap();
        assert_eq!(status.total, 5);
        assert_eq!(status.delivered, 1);
        assert_eq!(status.not_delivered, 4);
        assert_eq!(status.pending_retryable, 1);
        assert_eq!(status.waiting_retry, 1);
        assert_eq!(status.processing, 1);
        assert_eq!(status.stopped_after_errors, 1);
        assert_eq!(status.rows_with_errors, 2);
        assert_eq!(status.latest_error.as_deref(), Some("validation failed"));
    }

    #[test]
    fn test_mark_records_undeliverable_keeps_history_without_retrying() {
        let (mut db, _temp_dir) = create_test_db();
        let event_ts = days_ago(1);
        let ids = db.insert_events(&[event_json(event_ts)]).unwrap();

        let batch = db.dequeue_pending_batch(1).unwrap();
        assert_eq!(batch.len(), 1);
        db.mark_records_undeliverable(&[(ids[0], "validation failed".to_string())], unix_now())
            .unwrap();

        assert_eq!(db.count().unwrap(), 1);
        assert_eq!(db.count_retryable().unwrap(), 0);
        assert!(db.dequeue_pending_batch(1).unwrap().is_empty());
        assert_eq!(db.get_metric_history(0, None, &[1]).unwrap().len(), 1);

        let (delivered_ts, attempts, last_sync_error): (Option<i64>, i64, Option<String>) = db
            .conn
            .query_row(
                "SELECT delivered_ts, attempts, last_sync_error FROM metrics WHERE id = ?1",
                params![ids[0]],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(delivered_ts.is_none());
        assert_eq!(attempts, MAX_METRIC_UPLOAD_ATTEMPTS as i64);
        assert_eq!(last_sync_error.as_deref(), Some("validation failed"));
    }

    #[test]
    fn test_reingest_metrics_resets_delivery_state_in_half_open_event_time_range() {
        let (mut db, _temp_dir) = create_test_db();
        let now = unix_now();
        let from_ts = seconds_ago(200);
        let to_ts = seconds_ago(100);
        let event_jsons = [
            event_json(from_ts - 1),
            event_json(from_ts),
            event_json(from_ts + 50),
            event_json(to_ts - 1),
            event_json(to_ts),
            "not-json".to_string(),
        ];
        let ids = db
            .insert_events_with_delivered_ts(&event_jsons, Some(now))
            .unwrap();

        db.conn
            .execute(
                "UPDATE metrics \
                 SET attempts = 6, last_sync_error = 'stopped', last_sync_at = ?1, \
                     next_retry_at = ?1",
                params![now as i64],
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE metrics SET processing_started_at = ?1 WHERE id = ?2",
                params![now as i64, ids[1]],
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE metrics SET event_ts = NULL, event_kind = NULL WHERE id = ?1",
                params![ids[2]],
            )
            .unwrap();

        let reset = db.reingest_metrics(Some(from_ts), Some(to_ts)).unwrap();

        assert_eq!(reset, 2);
        struct DeliveryState {
            id: i64,
            delivered_ts: Option<i64>,
            attempts: i64,
            last_sync_error: Option<String>,
            last_sync_at: Option<i64>,
            next_retry_at: i64,
            processing_started_at: Option<i64>,
        }
        let rows: Vec<DeliveryState> = db
            .conn
            .prepare(
                "SELECT id, delivered_ts, attempts, last_sync_error, last_sync_at, \
                        next_retry_at, processing_started_at \
                 FROM metrics ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| {
                Ok(DeliveryState {
                    id: row.get(0)?,
                    delivered_ts: row.get(1)?,
                    attempts: row.get(2)?,
                    last_sync_error: row.get(3)?,
                    last_sync_at: row.get(4)?,
                    next_retry_at: row.get(5)?,
                    processing_started_at: row.get(6)?,
                })
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        for (index, row) in rows.iter().enumerate() {
            let in_range = matches!(index, 2..=3);
            if in_range {
                assert_eq!(row.delivered_ts, None, "row {} should be pending", row.id);
                assert_eq!(row.attempts, 0);
                assert_eq!(row.last_sync_error, None);
                assert_eq!(row.last_sync_at, None);
                assert_eq!(row.next_retry_at, 0);
                assert_eq!(row.processing_started_at, None);
            } else {
                assert_eq!(row.delivered_ts, Some(now as i64), "row {} changed", row.id);
                assert_eq!(row.attempts, 6);
                assert_eq!(row.last_sync_error.as_deref(), Some("stopped"));
                assert_eq!(row.last_sync_at, Some(now as i64));
                assert_eq!(row.next_retry_at, now as i64);
                assert_eq!(
                    row.processing_started_at,
                    (index == 1).then_some(now as i64)
                );
            }
        }
    }

    #[test]
    fn test_reingest_metrics_skips_completed_metadata_backfill() {
        let (mut db, _temp_dir) = create_test_db();
        let event_ts = seconds_ago(100);
        let ids = db
            .insert_events_with_delivered_ts(&[event_json(event_ts)], Some(unix_now()))
            .unwrap();

        db.backfill_event_metadata_batch_once(0, 100).unwrap();
        assert!(db.event_metadata_backfill_completed().unwrap());
        db.conn
            .execute(
                "UPDATE metrics SET event_ts = NULL, event_kind = NULL WHERE id = ?1",
                params![ids[0]],
            )
            .unwrap();

        assert_eq!(
            db.reingest_metrics(Some(event_ts - 1), Some(event_ts + 1))
                .unwrap(),
            0
        );
    }

    #[test]
    fn test_reingest_all_resets_rows_without_event_metadata() {
        let (mut db, _temp_dir) = create_test_db();
        let now = unix_now();
        let ids = db
            .insert_events_with_delivered_ts(
                &[event_json(seconds_ago(100)), "not-json".to_string()],
                Some(now),
            )
            .unwrap();
        db.conn
            .execute(
                "UPDATE metrics SET processing_started_at = ?1 WHERE id = ?2",
                params![now as i64, ids[0]],
            )
            .unwrap();

        assert_eq!(db.reingest_metrics(None, None).unwrap(), 1);
        assert_eq!(db.status().unwrap().pending_retryable, 1);
    }

    #[test]
    fn test_mark_records_delivered() {
        let (mut db, _temp_dir) = create_test_db();
        let ts1 = days_ago(3);
        let ts2 = days_ago(2);
        let ts3 = days_ago(1);

        let events = vec![event_json(ts1), event_json(ts2), event_json(ts3)];

        db.insert_events(&events).unwrap();

        // Dequeue newest rows and mark them delivered.
        let batch = db.dequeue_pending_batch(2).unwrap();
        let ids: Vec<i64> = batch.iter().map(|r| r.id).collect();

        db.mark_records_delivered(&ids, unix_now()).unwrap();

        // Verify only one remains pending.
        let count = db.count().unwrap();
        assert_eq!(count, 1);

        // Verify remaining pending row is the oldest one.
        let remaining = pending_event_jsons(&db);
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].contains(&format!("\"t\":{ts1}")));

        // Verify delivered rows are retained.
        let total: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM metrics", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, 3);
    }

    #[test]
    fn test_insert_events_with_delivered_ts_skips_batch() {
        let (mut db, _temp_dir) = create_test_db();

        let delivered_ts = unix_now();
        let delivered_event_ts = days_ago(2);
        let pending_event_ts = days_ago(1);
        let delivered = vec![event_json(delivered_event_ts)];
        let pending = vec![event_json(pending_event_ts)];

        db.insert_events_with_delivered_ts(&delivered, Some(delivered_ts))
            .unwrap();
        db.insert_events(&pending).unwrap();

        let batch = pending_event_jsons(&db);
        assert_eq!(batch.len(), 1);
        assert!(batch[0].contains(&format!("\"t\":{pending_event_ts}")));
        assert_eq!(db.count().unwrap(), 1);

        let total: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM metrics", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, 2);
    }

    #[test]
    fn usage_history_includes_the_window_start_even_with_a_repo_filter() {
        let (mut db, _dir) = create_test_db();
        db.insert_events(&[event_json_with_repo(days_ago(1), 9, "other")])
            .unwrap();
        let read = |since| db.usage_history(since, Some("example"), &[9]).unwrap();
        assert_eq!(read(42).1, None);
        db.conn
            .execute(
                "INSERT INTO schema_metadata (key, value) VALUES (?1, '42')",
                [LATEST_PRUNED_EVENT_TS],
            )
            .unwrap();
        // The date applies to the whole database, regardless of matching records.
        let (records, pruned) = read(42);
        assert!(records.is_empty());
        assert_eq!(pruned, Some(42));
        assert_eq!(read(43).1, None);
    }

    #[test]
    fn test_get_metric_history_reads_authoritative_metrics_table() {
        let (mut db, _temp_dir) = create_test_db();

        let delivered_ts = unix_now();
        let ts1 = days_ago(4);
        let ts2 = days_ago(3);
        let ts3 = days_ago(2);
        let ts4 = days_ago(1);
        let delivered = vec![event_json_with_repo(
            ts1,
            1,
            "https://github.com/acme/project",
        )];
        let pending = vec![
            event_json_with_repo(ts2, 4, "https://github.com/acme/project"),
            event_json_with_repo(ts3, 2, "https://github.com/acme/project"),
            event_json_with_repo(ts4, 5, "https://github.com/other/repo"),
        ];

        db.insert_events_with_delivered_ts(&delivered, Some(delivered_ts))
            .unwrap();
        db.insert_events(&pending).unwrap();

        let records = db
            .get_metric_history(0, Some("acme/project"), &[1, 4, 5])
            .unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].event_id, 1);
        assert_eq!(records[0].ts, ts1);
        assert_eq!(records[1].event_id, 4);
        assert_eq!(records[1].ts, ts2);

        // Delivered rows are retained for history, but only undelivered rows flush.
        assert_eq!(db.count().unwrap(), 3);
    }

    #[test]
    fn test_get_metric_history_reads_legacy_rows_before_and_after_metadata_backfill() {
        let (mut db, _temp_dir) = create_test_db();
        let ts1 = days_ago(2);
        let ts2 = days_ago(1);
        db.conn
            .execute(
                "INSERT INTO metrics (event_json) VALUES (?1), (?2)",
                params![
                    event_json_with_repo(ts1, 4, "https://github.com/acme/project"),
                    event_json_with_repo(ts2, 5, "https://github.com/acme/project"),
                ],
            )
            .unwrap();

        let before = db
            .get_metric_history(0, Some("acme/project"), &[4, 5])
            .unwrap();
        assert_eq!(
            before
                .iter()
                .map(|record| (record.event_id, record.ts))
                .collect::<Vec<_>>(),
            vec![(4, ts1), (5, ts2)]
        );

        let summary = db.backfill_event_metadata_batch(100).unwrap();
        assert_eq!(summary.scanned, 2);
        assert_eq!(summary.updated, 2);

        let after = db
            .get_metric_history(0, Some("acme/project"), &[4, 5])
            .unwrap();
        assert_eq!(
            after
                .iter()
                .map(|record| (record.event_id, record.ts))
                .collect::<Vec<_>>(),
            vec![(4, ts1), (5, ts2)]
        );
    }

    #[test]
    fn test_prunes_metric_rows_older_than_retention_by_event_timestamp() {
        let (mut db, _temp_dir) = create_test_db();

        let delivered_ts = unix_now();
        let old_event_ts = seconds_ago(MetricsDatabase::METRICS_RETENTION_SECS + 1);
        let recent_event_ts = seconds_ago(MetricsDatabase::METRICS_RETENTION_SECS - 1);
        let events = vec![event_json(old_event_ts), event_json(recent_event_ts)];

        db.insert_events_with_delivered_ts(&events, Some(delivered_ts))
            .unwrap();

        let total_after_prune: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM metrics", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total_after_prune, 1);

        let records = db.get_metric_history(0, None, &[1]).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].ts, recent_event_ts);
    }

    #[test]
    fn test_prunes_metric_rows_older_than_retention_by_cached_event_timestamp() {
        let (mut db, _temp_dir) = create_test_db();

        let old_event_ts = seconds_ago(MetricsDatabase::METRICS_RETENTION_SECS + 1);
        let recent_json_ts = days_ago(1);
        db.conn
            .execute(
                "INSERT INTO metrics (event_json, event_ts, event_kind) VALUES (?1, ?2, ?3)",
                params![event_json(recent_json_ts), old_event_ts as i64, 1],
            )
            .unwrap();

        db.prune_old_metrics_if_due().unwrap();

        let total: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM metrics", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, 0);
    }

    #[test]
    fn test_prunes_old_pending_metric_rows() {
        let (mut db, _temp_dir) = create_test_db();

        let old_event_ts = seconds_ago(MetricsDatabase::METRICS_RETENTION_SECS + 1);
        let recent_event_ts = days_ago(1);
        let pending = vec![event_json(old_event_ts), event_json(recent_event_ts)];

        db.insert_events(&pending).unwrap();

        let total: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM metrics", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(db.count().unwrap(), 1);

        let batch = pending_event_jsons(&db);
        assert_eq!(batch.len(), 1);
        assert!(batch[0].contains(&format!("\"t\":{recent_event_ts}")));
    }

    #[test]
    fn test_prunes_pending_rows_with_timestamp_even_when_kind_is_missing() {
        let (mut db, _temp_dir) = create_test_db();

        let old_event_ts = seconds_ago(MetricsDatabase::METRICS_RETENTION_SECS + 1);
        let recent_event_ts = days_ago(1);
        let pending = vec![
            format!(r#"{{"t":{old_event_ts},"v":{{}},"a":{{}}}}"#),
            format!(r#"{{"t":{recent_event_ts},"v":{{}},"a":{{}}}}"#),
        ];

        db.insert_events(&pending).unwrap();

        let total: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM metrics", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, 1);
        let remaining: String = db
            .conn
            .query_row("SELECT event_json FROM metrics", [], |row| row.get(0))
            .unwrap();
        assert!(remaining.contains(&format!("\"t\":{recent_event_ts}")));
    }

    fn prune_state(db: &MetricsDatabase) -> (u64, Option<u64>, Vec<i64>) {
        let last: String = db
            .conn
            .query_row(
                "SELECT value FROM schema_metadata WHERE key = 'metrics_last_prune_ts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let mut stmt = db
            .conn
            .prepare("SELECT id FROM metrics ORDER BY id")
            .unwrap();
        let ids = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        (
            last.parse().unwrap(),
            latest_pruned_event_ts(&db.conn).unwrap(),
            ids,
        )
    }

    #[test]
    fn retention_reset_protects_history_in_both_connection_orders() {
        let now = 1_700_000_000_u32;
        let due = u64::from(now);
        let last = due - 2 * 86_400;
        let recent = event_json(now - 10 * 86_400);
        let expired = now - 366 * 86_400;
        for live_first in [true, false] {
            let (mut live, dir) = create_test_db();
            let path = dir.path().join("test-metrics.db");
            live.set_retention_days(NonZeroU32::new(7)).unwrap();
            live.prune_old_metrics_at(last).unwrap();
            for ts in [now - 10 * 86_400, expired] {
                live.conn
                    .execute(
                        "INSERT INTO metrics (event_json, delivered_ts)
                         VALUES (?1, NULL), (?1, ?2)",
                        params![event_json(ts), now],
                    )
                    .unwrap();
            }
            let stale = live.old_metric_row_ids(due - 7 * 86_400).unwrap();
            assert_eq!(stale.ids, [1, 2, 3, 4]);
            MetricsDatabase::open_at_path(&path)
                .unwrap()
                .set_retention_days(None)
                .unwrap();
            live.commit_prune(due, stale).unwrap();
            assert_eq!(prune_state(&live), (last, None, vec![1, 2, 3, 4]));

            let mut fresh = MetricsDatabase::open_at_path(&path).unwrap();
            let (first, second) = if live_first {
                (&mut live, &mut fresh)
            } else {
                (&mut fresh, &mut live)
            };
            first.prune_old_metrics_at(due).unwrap();
            let expected = (due, Some(u64::from(expired)), vec![1, 2]);
            assert_eq!(prune_state(second), expected);
            second.prune_old_metrics_at(due + 1).unwrap();
            drop((live, fresh));

            let db = MetricsDatabase::open_at_path(&path).unwrap();
            assert_eq!(saved_retention_days(&db.conn).unwrap(), None);
            assert_eq!(prune_state(&db), expected);
            for (id, delivered) in [(1, None), (2, Some(now))] {
                let row: (String, Option<u32>) = db
                    .conn
                    .query_row(
                        "SELECT event_json, delivered_ts FROM metrics WHERE id = ?1",
                        [id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(row.0, recent);
                assert_eq!(row.1, delivered);
            }
        }
    }

    #[test]
    fn invalid_retention_keeps_committed_rows_until_a_valid_limit_is_set() {
        let (mut db, _dir) = create_test_db();
        db.prune_old_metrics_at(1).unwrap();
        db.conn
            .execute_batch("INSERT INTO schema_metadata VALUES ('metrics_retention_days', '+7')")
            .unwrap();
        let ids = db
            .insert_events(&[event_json(99), event_json(100), "undated".into()])
            .unwrap();
        db.mark_records_delivered(&ids[1..2], 1).unwrap();
        assert_eq!(prune_state(&db), (1, None, ids.clone()));
        assert_eq!(db.count().unwrap(), 2);

        db.set_retention_days(NonZeroU32::new(7)).unwrap();
        let due = 7 * 86_400 + 100;
        db.prune_old_metrics_at(due).unwrap();
        assert_eq!(prune_state(&db), (due, Some(99), vec![ids[1], ids[2]]));
    }

    #[test]
    fn fallback_cannot_supply_a_retention_limit() {
        let dir = TempDir::new().unwrap();
        let mut db = MetricsDatabase::new_fallback_at_path(&dir.path().join("temp.db")).unwrap();
        assert!(db.set_retention_days(NonZeroU32::new(7)).is_err());
        db.prune_old_metrics_at(1).unwrap();
        db.conn
            .execute_batch("INSERT INTO schema_metadata VALUES ('metrics_retention_days', '7')")
            .unwrap();
        let ids = db.insert_events(&[event_json(days_ago(10))]).unwrap();
        assert_eq!(prune_state(&db), (1, None, ids));
    }

    #[test]
    fn prune_history_respects_daily_gate_and_strict_cutoff() {
        let (mut db, _dir) = create_test_db();
        let due = MetricsDatabase::METRICS_RETENTION_SECS + 100;
        let last = due - MetricsDatabase::METRICS_PRUNE_INTERVAL_SECS;
        db.prune_old_metrics_at(last).unwrap();
        db.conn
            .execute_batch(
                r#"INSERT INTO metrics (event_json, event_ts, delivered_ts) VALUES
                   ('{"t":200}', 97, NULL), ('{"t":98}', -1, 200), ('undated', NULL, 99),
                   ('{"t":1}', 100, 1), ('undated', NULL, 100), ('undated', NULL, NULL)"#,
            )
            .unwrap();
        db.prune_old_metrics_at(due - 1).unwrap();
        assert_eq!(prune_state(&db), (last, None, vec![1, 2, 3, 4, 5, 6]));
        db.prune_old_metrics_at(due).unwrap();
        assert_eq!(prune_state(&db), (due, Some(98), vec![4, 5, 6]));
    }

    #[test]
    fn prune_reuses_the_metadata_lookup_from_open() {
        let (db, dir) = create_test_db();
        drop(db);
        let mut db = MetricsDatabase::open_at_path(&dir.path().join("test-metrics.db")).unwrap();
        let steps = |db: &MetricsDatabase| {
            db.conn
                .prepare_cached(METADATA_VALUE_SQL)
                .unwrap()
                .get_status(StatementStatus::VmStep)
        };
        let after_open = steps(&db);
        assert!(after_open > 0);

        let events = [event_json(42), event_json(days_ago(1))];
        let ids = db.insert_events(&events).unwrap();
        assert!(steps(&db) > after_open);
        let (_, latest, kept) = prune_state(&db);
        assert_eq!(latest, Some(42));
        assert_eq!(kept, [ids[1]]);
    }

    #[test]
    fn prune_timestamp_matches_full_json_parsing() {
        for json in [
            r#"{"e":1,"a":{"tool":"test"},"v":[1,2]}"#,
            r#"{"a":{"t":1},"v":"t"}"#,
            r#"{"\u0074":4294967295}"#,
            r#"{"\\u0074":1}"#,
            r#"{"\u0074":1,"t":0}"#,
            r#"{"t":1,"\u0074":null}"#,
            r#"{"t":4294967296}"#,
            r#"{"t":1.0}"#,
            r#"{"t":1,"other":1e999}"#,
            r#"{"t":1,"other":"\uD800"}"#,
            r#"{"v":["#,
            r#"{"t":1} trailing"#,
            r#"  {"v":[true,{"t":200}],"e":1,"\u0074":99}  "#,
            r#"{"t":[1],"t":7}"#,
            r#"{"t":7,"t":{"t":8}}"#,
            r#"{"t":-0}"#,
            r#"{"t":1e0}"#,
            r#"{"a":{"\uDC00":0},"t":1}"#,
            r#"{"t":1,"a":[{"too_big":1e9999}]}"#,
            r#"{"t":1,"a":"\uD83D\uDE00"}"#,
            r#"{"\u0024key":0,"t":12}"#,
            r#"{"t":1}{"t":2}"#,
            r#"[{"t":1}]"#,
            r#"{"$serde_json::private::RawValue":"{\"t\":12}"}"#,
        ] {
            let expected = serde_json::from_str::<Value>(json)
                .ok()
                .as_ref()
                .and_then(extract_metric_event_ts_from_value);
            assert_eq!(extract_metric_event_ts(json), expected, "{json}");
        }
    }

    #[test]
    fn prune_timestamp_observes_json_depth_limit() {
        for depth in [125, 126, 127, 128] {
            let nested = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
            for json in [
                format!(r#"{{"t":5,"v":{nested}}}"#),
                format!(r#"{{"v":{nested},"\u0074":5}}"#),
            ] {
                let expected = serde_json::from_str::<Value>(&json)
                    .ok()
                    .as_ref()
                    .and_then(extract_metric_event_ts_from_value);
                assert_eq!(extract_metric_event_ts(&json), expected, "depth {depth}");
            }
        }
    }

    #[test]
    fn prune_distinguishes_missing_and_escaped_event_dates() {
        let (mut db, _dir) = create_test_db();
        let due = MetricsDatabase::METRICS_RETENTION_SECS + 100;
        db.conn
            .execute_batch(
                r#"INSERT INTO metrics (event_json, delivered_ts) VALUES
                   ('{"v":[1,2]}', 99), ('{"v":[1,2]}', 100), ('{"v":[1,2]}', NULL),
                   ('{"\u0074":100}', 1), ('{"\u0074":97}', NULL),
                   ('{"t":101,"v":["\uD800"]}', 99), ('{"a":{"\uDC00":0},"t":102}', 99)"#,
            )
            .unwrap();
        db.prune_old_metrics_at(due).unwrap();
        assert_eq!(prune_state(&db), (due, Some(97), vec![2, 3, 4]));
    }

    #[test]
    fn prune_reuses_the_scan_after_invalid_utf8() {
        let (mut db, _dir) = create_test_db();
        let due = MetricsDatabase::METRICS_RETENTION_SECS + 100;
        db.prune_old_metrics_at(1).unwrap();
        db.conn
            .execute_batch(
                r#"INSERT INTO metrics (event_json, event_ts, delivered_ts) VALUES
                   ('{"t":42}', NULL, NULL),
                   ('{"t":2,"\u0074":100}', NULL, 3),
                   ('{"nested":{"t":100}}', NULL, 99),
                   ('{"t":18446744073709551616}', NULL, 99),
                   ('{"t":2', NULL, NULL),
                   (CAST(X'FF' AS TEXT), 31, NULL)"#,
            )
            .unwrap();
        assert!(db.old_metric_row_ids(100).is_err());
        assert_eq!(prune_state(&db), (1, None, vec![1, 2, 3, 4, 5, 6]));

        db.conn
            .execute(
                "UPDATE metrics SET event_json = ?1 WHERE id = 6",
                [event_json(200)],
            )
            .unwrap();
        db.prune_old_metrics_at(due).unwrap();
        assert_eq!(prune_state(&db), (due, Some(42), vec![2, 5]));
    }

    #[test]
    fn prune_history_keeps_the_latest_deleted_event_date() {
        let (mut db, dir) = create_test_db();
        for (event, expected) in [
            ("undated".into(), None),
            (event_json(0), Some(0)),
            (event_json(42), Some(42)),
            (event_json(11), Some(42)),
            ("undated".into(), Some(42)),
        ] {
            db.conn
                .execute_batch("DELETE FROM schema_metadata WHERE key = 'metrics_last_prune_ts'")
                .unwrap();
            db.insert_events_with_delivered_ts(&[event], Some(1))
                .unwrap();
            let (_, date, ids) = prune_state(&db);
            assert!(ids.is_empty());
            assert_eq!(date, expected);
        }
        drop(db);
        let db = MetricsDatabase::open_at_path(&dir.path().join("test-metrics.db")).unwrap();
        assert_eq!(latest_pruned_event_ts(&db.conn).unwrap(), Some(42));
    }

    #[test]
    fn prune_history_rolls_back_incomplete_cleanup() {
        for failure in [
            "BEFORE UPDATE ON schema_metadata WHEN NEW.key = 'metrics_last_prune_ts'
             BEGIN SELECT RAISE(IGNORE); END",
            "BEFORE DELETE ON metrics WHEN OLD.id = 2 AND NOT EXISTS
             (SELECT 1 FROM metrics WHERE id = 1) BEGIN SELECT RAISE(IGNORE); END",
            "BEFORE UPDATE ON schema_metadata WHEN NEW.key = 'metrics_latest_pruned_event_ts'
             AND NOT EXISTS (SELECT 1 FROM metrics) BEGIN SELECT RAISE(IGNORE); END",
            "AFTER UPDATE ON schema_metadata WHEN NEW.key = 'metrics_latest_pruned_event_ts'
             BEGIN SELECT RAISE(FAIL, 'history write failed'); END",
        ] {
            let (mut db, dir) = create_test_db();
            db.conn
                .execute_batch(&format!(
                    r#"INSERT INTO schema_metadata VALUES ('metrics_last_prune_ts', '1'),
                       ('metrics_latest_pruned_event_ts', '2');
                       INSERT INTO metrics (event_json) VALUES ('{{"t":31}}'), ('{{"t":42}}');
                       CREATE TRIGGER reject_prune {failure};"#
                ))
                .unwrap();
            assert!(db.prune_old_metrics_if_due().is_err());
            drop(db);
            let path = dir.path().join("test-metrics.db");
            let mut db = MetricsDatabase::open_at_path(&path).unwrap();
            assert_eq!(prune_state(&db), (1, Some(2), vec![1, 2]));
            db.conn.execute_batch("DROP TRIGGER reject_prune").unwrap();
            db.prune_old_metrics_if_due().unwrap();
            assert!(metric_metadata_rows(&db).is_empty());
            assert_eq!(latest_pruned_event_ts(&db.conn).unwrap(), Some(42));
        }
    }

    #[test]
    fn prune_history_failure_preserves_committed_insert_and_delivery() {
        let (mut db, dir) = create_test_db();
        let path = dir.path().join("test-metrics.db");
        let recent = days_ago(1);
        let events = [event_json(42), event_json(recent)];
        db.conn
            .execute_batch(
                "INSERT INTO schema_metadata VALUES ('metrics_last_prune_ts', '1');
                 CREATE TRIGGER fail_date BEFORE INSERT ON schema_metadata
                 WHEN NEW.key = 'metrics_latest_pruned_event_ts'
                 BEGIN SELECT RAISE(ABORT, 'history write failed'); END;",
            )
            .unwrap();
        let reopen = |db: MetricsDatabase| {
            drop(db);
            MetricsDatabase::open_at_path(&path).unwrap()
        };
        let check_row = |db: &MetricsDatabase, id: i64, ts: u32, delivered: Option<u64>| {
            let row: (String, u32, Option<u64>) = db
                .conn
                .query_row(
                    "SELECT event_json, event_ts, delivered_ts FROM metrics WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(row, (event_json(ts), ts, delivered));
        };
        // SQLite counts the completed marker update and DELETE even after rollback.
        let cleanup_changes = 2;
        let changes = |db: &MetricsDatabase| -> i64 {
            db.conn
                .query_row("SELECT total_changes()", [], |r| r.get(0))
                .unwrap()
        };

        let before = changes(&db);
        let ids = db.insert_events(&events).unwrap();
        assert_eq!(ids, [1, 2]);
        assert_eq!(changes(&db) - before, 2 + cleanup_changes);
        db = reopen(db);
        assert_eq!(prune_state(&db), (1, None, vec![1, 2]));
        check_row(&db, 1, 42, None);
        check_row(&db, 2, recent, None);

        let before = changes(&db);
        let delivered = unix_now();
        db.mark_records_delivered(&ids[1..], delivered).unwrap();
        assert_eq!(changes(&db) - before, 1 + cleanup_changes);
        db = reopen(db);
        assert_eq!(prune_state(&db), (1, None, vec![1, 2]));
        check_row(&db, 1, 42, None);
        check_row(&db, 2, recent, Some(delivered));

        db.conn.execute_batch("DROP TRIGGER fail_date").unwrap();
        db.mark_records_delivered(&ids[..1], delivered).unwrap();
        db = reopen(db);
        let (last, latest, kept) = prune_state(&db);
        assert!(last > 1);
        assert_eq!(latest, Some(42));
        assert_eq!(kept, [2]);
        check_row(&db, 2, recent, Some(delivered));
    }

    #[test]
    fn prune_rechecks_delivery_after_requeue() {
        let (mut db, dir) = create_test_db();
        let mut peer = MetricsDatabase::open_at_path(&dir.path().join("test-metrics.db")).unwrap();
        db.prune_old_metrics_if_due().unwrap(); // Keep setup and redelivery from pruning.
        let due = prune_state(&db).0 + MetricsDatabase::METRICS_PRUNE_INTERVAL_SECS;
        let cutoff = due - MetricsDatabase::METRICS_RETENTION_SECS;
        let events = [
            "undated".into(),
            event_json(3),
            "{}".into(),
            r#"{"t":5}"#.into(),
            "{}".into(),
            event_json(days_ago(1)),
        ];
        let ids = db
            .insert_events_with_delivered_ts(&events, Some(1))
            .unwrap();
        let selected = db.old_metric_row_ids(cutoff).unwrap();
        assert_eq!(selected.ids.len(), 5);
        assert_eq!(peer.reingest_metrics(None, None).unwrap(), 6);
        peer.mark_records_delivered(&ids[2..3], cutoff).unwrap();
        peer.mark_records_delivered(&ids[4..5], cutoff - 1).unwrap();
        db.commit_prune(due, selected).unwrap();

        assert_eq!(
            prune_state(&peer),
            (due, Some(5), vec![ids[0], ids[2], ids[5]])
        );
        assert_eq!(pending_event_jsons(&peer), [events[5].as_str(), "undated"]);
    }

    #[test]
    fn prune_accepts_a_competing_cleanup() {
        let (mut db, dir) = create_test_db();
        let mut peer = MetricsDatabase::open_at_path(&dir.path().join("test-metrics.db")).unwrap();
        let due = MetricsDatabase::METRICS_RETENTION_SECS + 100;
        db.conn
            .execute_batch(r#"INSERT INTO metrics (event_json) VALUES ('{"t":98}'), ('{"t":99}')"#)
            .unwrap();
        let selected = db.old_metric_row_ids(100).unwrap();
        assert_eq!(selected.ids, [1, 2]);
        peer.prune_old_metrics_at(due - 1).unwrap(); // ID 2 is exactly at the peer's cutoff.
        db.commit_prune(due, selected).unwrap();
        assert_eq!(prune_state(&db), (due - 1, Some(98), vec![2]));
    }

    #[test]
    fn prune_rolls_back_an_ignored_delivery_delete() {
        let (mut db, _dir) = create_test_db();
        db.prune_old_metrics_at(1).unwrap();
        db.conn
            .execute_batch(
                r#"INSERT INTO metrics (event_json, delivered_ts)
                   VALUES ('{"t":3}', NULL), ('{}', 1);
                   CREATE TRIGGER reject_delete BEFORE DELETE ON metrics
                   WHEN OLD.id = 2 AND NOT EXISTS (SELECT 1 FROM metrics WHERE id = 1)
                   BEGIN SELECT RAISE(IGNORE); END"#,
            )
            .unwrap();
        assert!(db.prune_old_metrics_if_due().is_err());
        assert_eq!(prune_state(&db), (1, None, vec![1, 2]));
        db.conn.execute_batch("DROP TRIGGER reject_delete").unwrap();
        db.prune_old_metrics_if_due().unwrap();
        assert_eq!(latest_pruned_event_ts(&db.conn).unwrap(), Some(3));
        assert!(metric_metadata_rows(&db).is_empty());
    }

    #[test]
    fn test_prunes_malformed_delivered_rows_by_delivered_timestamp() {
        let (mut db, _temp_dir) = create_test_db();

        let old_delivered_ts =
            unix_now().saturating_sub(MetricsDatabase::METRICS_RETENTION_SECS + 1);
        db.insert_events_with_delivered_ts(&["not-json".to_string()], Some(old_delivered_ts))
            .unwrap();

        let total: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM metrics", [], |row| row.get(0))
            .unwrap();
        assert_eq!(total, 0);
    }

    #[test]
    fn test_empty_operations() {
        let (mut db, _temp_dir) = create_test_db();

        // Insert empty should succeed
        db.insert_events(&[]).unwrap();

        // Dequeue from empty should return empty.
        let batch = db.dequeue_pending_batch(10).unwrap();
        assert!(batch.is_empty());

        // Marking an empty set delivered should succeed.
        db.mark_records_delivered(&[], 1_700_000_000).unwrap();

        // Count empty should return 0
        let count = db.count().unwrap();
        assert_eq!(count, 0);

        let status = db.status().unwrap();
        assert_eq!(status.total, 0);
        assert_eq!(status.delivered, 0);
        assert_eq!(status.not_delivered, 0);
        assert_eq!(status.pending_retryable, 0);
        assert_eq!(status.waiting_retry, 0);
        assert_eq!(status.processing, 0);
        assert_eq!(status.stopped_after_errors, 0);
        assert_eq!(status.rows_with_errors, 0);
        assert_eq!(status.latest_error, None);
    }

    #[test]
    fn test_database_path() {
        let path = MetricsDatabase::database_path().unwrap();
        assert!(path.to_string_lossy().contains(".git-ai"));
        assert!(path.to_string_lossy().contains("internal"));
        assert!(path.to_string_lossy().ends_with("metrics-db"));
    }

    #[test]
    fn test_should_emit_agent_usage_rate_limit() {
        let (mut db, _temp_dir) = create_test_db();
        let prompt_id = "prompt-123";

        // First event for a prompt should be allowed.
        assert!(
            db.should_emit_agent_usage(prompt_id, 1_700_000_000, 300)
                .unwrap()
        );
        // Subsequent event inside the window should be throttled.
        assert!(
            !db.should_emit_agent_usage(prompt_id, 1_700_000_120, 300)
                .unwrap()
        );
        // Event outside the window should be allowed again.
        assert!(
            db.should_emit_agent_usage(prompt_id, 1_700_000_301, 300)
                .unwrap()
        );
    }
}
