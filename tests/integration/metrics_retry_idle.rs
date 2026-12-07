use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use git_ai::sqlite::open_with_memory_limits;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

#[test]
fn metrics_db_offline_compact_reclaims_legacy_pages_preserving_pending_uploads() {
    use crate::repos::test_repo::DaemonTestScope;
    use git_ai::metrics::db::MetricsDatabase;
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metrics.db");
    let env = [
        ("GIT_AI_TEST_METRICS_DB_PATH", path.to_str().unwrap()),
        ("GIT_AI_METRICS_RETENTION_DAYS", "30"),
    ];
    let compact = || repo.git_ai_with_env(&["metrics-db", "compact"], &env);
    let status = || repo.git_ai_with_env(&["metrics-db", "status"], &env);
    drop(MetricsDatabase::open_at_path(&path).unwrap());
    let db = open_with_memory_limits(&path).unwrap();
    db.execute_batch(
        r#"PRAGMA auto_vacuum=NONE; VACUUM;
        INSERT INTO metrics(event_json, event_kind, event_ts, delivered_ts)
          VALUES ('"' || hex(zeroblob(2000000)) || '"', 5, 1, 2);
        INSERT INTO metrics(event_json, event_kind, event_ts, attempts)
          VALUES ('"pending"', 5, unixepoch(), 2);
        PRAGMA wal_checkpoint(TRUNCATE); BEGIN IMMEDIATE;"#,
    )
    .unwrap();
    let before = fs::metadata(&path).unwrap().len();
    assert!(status().unwrap().contains("WAL"));
    assert!(compact().is_err(), "must not contend with another writer");
    db.execute_batch("ROLLBACK; BEGIN; SELECT * FROM schema_metadata;")
        .unwrap();
    assert!(compact().is_err(), "must not compact behind a reader");
    assert_eq!(
        db.query_row("SELECT count(*) FROM metrics", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    drop(db);
    assert!(
        repo.git_ai_with_env(&["metrics-db", "compact", "--force"], &env)
            .is_err()
    );
    compact().unwrap();
    let wal = fs::metadata(dir.path().join("metrics.db-wal")).map_or(0, |f| f.len());
    assert!(fs::metadata(&path).unwrap().len() + wal < before / 2);
    let db = open_with_memory_limits(&path).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "auto_vacuum", |row| row.get::<_, i64>(0))
            .unwrap(),
        2,
        "one offline rebuild enables automatic reclaim for legacy databases"
    );
    let preserved: i64 = db.query_row(
        "SELECT count(*) FROM metrics WHERE id=2 AND delivered_ts IS NULL AND attempts=2 AND event_json='\"pending\"'",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(preserved, 1);
    assert_eq!(
        db.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    db.execute_batch("UPDATE schema_metadata SET value='999' WHERE key='version'")
        .unwrap();
    drop(db);
    assert!(
        compact()
            .unwrap_err()
            .contains("Unsupported metrics schema")
    );
}

#[test]
fn metrics_db_expires_history_before_discarding_events_for_space() {
    use crate::repos::test_repo::DaemonTestScope;
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    let path = repo.test_home_path().join(".git-ai/internal/metrics-db");
    drop(git_ai::metrics::db::MetricsDatabase::open_at_path(&path).unwrap());
    let db = open_with_memory_limits(&path).unwrap();
    // Late arrivals (e.g. a transcript backfill) need not be in event-time order.
    db.execute_batch(
        "INSERT INTO metrics(event_json, event_kind, event_ts, attempts) VALUES
            (zeroblob(600000), 5, unixepoch() - 8 * 86400, 0),
            (zeroblob(600000), 5, unixepoch() - 31 * 86400, 0),
            ('retry', 5, 1, 1),
            ('commit', 1, 1, 0);
         INSERT INTO metrics(event_json, event_kind, event_ts, next_retry_at)
            VALUES ('scheduled', 5, 1, unixepoch() + 60);",
    )
    .unwrap();
    drop(db);
    repo.git_ai(&["config", "set", "metrics_retention_days", "30"])
        .unwrap();
    repo.git_ai(&["config", "set", "metrics_max_size_mb", "1"])
        .unwrap();
    let compact = |api_key, discard| {
        let mut args = vec!["metrics-db", "compact"];
        if discard {
            args.push("--discard-unsent-events");
        }
        repo.git_ai_with_env(
            &args,
            &[
                ("GIT_AI_TEST_METRICS_DB_PATH", path.to_str().unwrap()),
                ("GIT_AI_API_KEY", api_key),
                ("GIT_AI_API_BASE_URL", git_ai::config::DEFAULT_API_BASE_URL),
            ],
        )
    };
    assert!(compact("fixture", true).is_err());
    assert!(compact("", false).unwrap().contains("Removed 0 rows"));
    let credentials = path.with_file_name("credentials");
    fs::write(&credentials, "unreadable").unwrap();
    assert!(compact("", true).is_err());
    fs::remove_file(credentials).unwrap();
    let signed_out = compact("", true).unwrap();
    assert!(signed_out.contains("Removed 2 rows"), "{signed_out}");
    let ids: String = open_with_memory_limits(&path)
        .unwrap()
        .query_row(
            "SELECT group_concat(id) FROM (SELECT id FROM metrics ORDER BY id)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ids, "1,3,5");
}

#[test]
#[cfg(unix)]
fn metrics_db_does_not_treat_a_broken_config_link_as_signed_out() {
    use crate::repos::test_repo::DaemonTestScope;
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    let path = repo.test_home_path().join(".git-ai/internal/metrics-db");
    drop(git_ai::metrics::db::MetricsDatabase::open_at_path(&path).unwrap());
    open_with_memory_limits(&path)
        .unwrap()
        .execute_batch("INSERT INTO metrics(event_json, event_kind, event_ts) VALUES ('{}', 5, 1)")
        .unwrap();
    let config = repo.test_home_path().join(".git-ai/config.json");
    fs::rename(&config, config.with_extension("original")).unwrap();
    std::os::unix::fs::symlink("unavailable.json", &config).unwrap();
    let error = repo
        .git_ai_with_env(
            &["metrics-db", "compact"],
            &[
                ("GIT_AI_TEST_METRICS_DB_PATH", path.to_str().unwrap()),
                ("GIT_AI_METRICS_RETENTION_DAYS", "1"),
            ],
        )
        .unwrap_err();
    assert!(error.contains("Cannot read metrics policy"));
}

#[test]
fn metrics_db_retries_the_real_file_after_unavailable_storage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metrics.db");
    // Simulate a failed SQLite open, then make the storage available again.
    fs::create_dir(&path).unwrap();
    let repo =
        TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", path.to_str().unwrap())]);
    fs::write(repo.path().join("f"), "one").unwrap();
    repo.stage_all_and_commit("While storage is unavailable")
        .unwrap();
    repo.sync_daemon();
    fs::remove_dir(&path).unwrap();
    fs::write(repo.path().join("f"), "two").unwrap();
    repo.stage_all_and_commit("After recovery").unwrap();
    repo.sync_daemon();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.is_file() {
        assert!(
            Instant::now() < deadline,
            "daemon abandoned the real database"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn metrics_db_compact_refuses_live_daemon_but_status_works() {
    let repo = TestRepo::new_dedicated_daemon();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metrics.db");
    let env = [("GIT_AI_TEST_METRICS_DB_PATH", path.to_str().unwrap())];
    repo.git_ai_with_env(&["metrics-db"], &env).unwrap();
    assert!(
        !path.exists(),
        "status must not initialize a missing database"
    );
    drop(git_ai::metrics::db::MetricsDatabase::open_at_path(&path).unwrap());
    repo.git_ai_with_env(&["metrics-db", "status"], &env)
        .unwrap();
    let error = repo
        .git_ai_with_env(&["metrics-db", "compact"], &env)
        .unwrap_err();
    assert!(error.contains("bg shutdown"));
}

#[test]
fn metrics_db_finishes_cleanup_without_more_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metrics.db");
    drop(git_ai::metrics::db::MetricsDatabase::open_at_path(&path).unwrap());
    let db = open_with_memory_limits(&path).unwrap();
    // More than one prune batch, plus an unsent event of the same age.
    db.execute_batch(
        "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i < 400)
         INSERT INTO metrics(event_json,event_ts,event_kind,delivered_ts)
         SELECT '{}', unixepoch()-10*86400, 5, unixepoch() FROM seq;
         INSERT INTO metrics(event_json,event_ts,event_kind)
         VALUES ('{}', unixepoch()-10*86400, 5);",
    )
    .unwrap();
    let repo = TestRepo::new_with_daemon_env(&[
        ("GIT_AI_TEST_METRICS_DB_PATH", path.to_str().unwrap()),
        ("GIT_AI_METRICS_RETENTION_DAYS", "7"),
    ]);
    fs::write(repo.path().join("f"), "one\n").unwrap();
    repo.stage_all_and_commit("Record a metric").unwrap();
    repo.filename("f")
        .assert_committed_lines(lines!["one".unattributed_human()]);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let first: i64 = db
            .query_row("SELECT min(id) FROM metrics", [], |r| r.get(0))
            .unwrap();
        if first == 401 {
            break;
        }
        assert!(Instant::now() < deadline, "cleanup stalled at {first}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn metrics_db_opted_in_signed_out_users_reclaim_disk_while_tracking() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metrics.db");
    drop(git_ai::metrics::db::MetricsDatabase::open_at_path(&path).unwrap());
    let db = open_with_memory_limits(&path).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "auto_vacuum", |row| row.get::<_, i64>(0))
            .unwrap(),
        2
    );
    db.execute_batch(
        "INSERT INTO metrics(event_json,event_kind,event_ts,attempts) VALUES
           (zeroblob(700000),9,unixepoch()-10*86400,0),
           (zeroblob(700000),4,unixepoch()-31*86400,0),
           (zeroblob(700000),5,unixepoch()-20*86400,0),
           ('{}',1,1,2);
         INSERT INTO agent_usage_throttle VALUES ('example', 1);
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    let disk = || {
        fs::metadata(&path).unwrap().len()
            + fs::metadata(dir.path().join("metrics.db-wal")).map_or(0, |f| f.len())
    };
    let before = disk();
    // Keep the daemon's first idle tick from completing a default-policy
    // pass before the test sets the explicit opt-in.
    db.execute_batch(
        "BEGIN IMMEDIATE; INSERT INTO schema_metadata VALUES ('metrics_last_prune_ts','0')",
    )
    .unwrap();
    let repo = TestRepo::new_with_daemon_env(&[
        ("GIT_AI_TEST_METRICS_DB_PATH", path.to_str().unwrap()),
        ("GIT_AI_API_BASE_URL", git_ai::config::DEFAULT_API_BASE_URL),
        ("GIT_AI_METRICS_RETENTION_DAYS", "30"),
        ("GIT_AI_METRICS_MAX_SIZE_MB", "1"),
    ]);
    repo.git_ai(&["config", "set", "metrics_discard_unsent_events", "true"])
        .unwrap();
    db.execute_batch("COMMIT").unwrap();
    fs::write(repo.path().join("f"), "one\n").unwrap();
    repo.stage_all_and_commit("Record a metric").unwrap();
    repo.filename("f")
        .assert_committed_lines(lines!["one".unattributed_human()]);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let ids: String = db
            .query_row(
                "SELECT group_concat(id) FROM (SELECT id FROM metrics WHERE id<=4 ORDER BY id)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if ids == "3,4" && disk() < before / 2 {
            break;
        }
        assert!(Instant::now() < deadline, "cleanup stalled: {ids}");
        std::thread::sleep(Duration::from_millis(200));
    }
    let last: i64 = db
        .query_row(
            "SELECT last_sent_ts FROM agent_usage_throttle WHERE prompt_id='example'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(last, 1);
    repo.sync_daemon();
}

#[test]
fn metrics_db_compact_packs_partially_empty_pages() {
    use crate::repos::test_repo::DaemonTestScope;
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    let path = repo.test_home_path().join("metrics.db");
    drop(git_ai::metrics::db::MetricsDatabase::open_at_path(&path).unwrap());
    let db = open_with_memory_limits(&path).unwrap();
    db.execute_batch(
        "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i < 10000)
         INSERT INTO metrics(event_json,event_ts,event_kind)
         SELECT zeroblob(670), unixepoch(), 5 FROM seq;
         DELETE FROM metrics WHERE id % 4 = 0;",
    )
    .unwrap();
    drop(db);
    let before = fs::metadata(&path).unwrap().len();
    repo.git_ai_with_env(
        &["metrics-db", "compact"],
        &[("GIT_AI_TEST_METRICS_DB_PATH", path.to_str().unwrap())],
    )
    .unwrap();
    assert!(fs::metadata(&path).unwrap().len() < before);
}

fn seed_version_4_metrics_db(path: &Path) {
    let conn = open_with_memory_limits(path).unwrap();
    conn.execute_batch(
        r#"
        PRAGMA journal_mode=WAL;
        CREATE TABLE schema_metadata (
            key TEXT PRIMARY KEY NOT NULL,
            value TEXT NOT NULL
        );
        INSERT INTO schema_metadata (key, value) VALUES ('version', '4');
        CREATE TABLE metrics (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            event_json TEXT NOT NULL,
            delivered_ts INTEGER,
            attempts INTEGER NOT NULL DEFAULT 0,
            last_sync_error TEXT,
            last_sync_at INTEGER,
            next_retry_at INTEGER NOT NULL DEFAULT 0,
            processing_started_at INTEGER,
            event_ts INTEGER DEFAULT NULL,
            event_kind INTEGER DEFAULT NULL,
            trace_id TEXT DEFAULT NULL,
            session_id TEXT DEFAULT NULL,
            parent_session_id TEXT DEFAULT NULL,
            tool TEXT DEFAULT NULL,
            external_session_id TEXT DEFAULT NULL,
            external_parent_session_id TEXT DEFAULT NULL,
            external_event_id TEXT DEFAULT NULL,
            external_parent_event_id TEXT DEFAULT NULL,
            external_tool_use_id TEXT DEFAULT NULL
        );
        CREATE INDEX metrics_pending_retry
            ON metrics (delivered_ts, next_retry_at, id)
            WHERE delivered_ts IS NULL;
        CREATE INDEX metrics_processing_started_at
            ON metrics (processing_started_at)
            WHERE delivered_ts IS NULL AND processing_started_at IS NOT NULL;
        WITH RECURSIVE exhausted(n) AS (
            VALUES(1)
            UNION ALL
            SELECT n + 1 FROM exhausted WHERE n < 20000
        )
        INSERT INTO metrics (
            event_json,
            attempts,
            last_sync_error,
            next_retry_at,
            event_ts,
            event_kind,
            tool
        )
        SELECT
            '{"t":1,"e":1,"v":{},"a":{}}',
            6,
            'Generic error: Unauthorized',
            0,
            unixepoch(),
            1,
            'codex'
        FROM exhausted;
        "#,
    )
    .unwrap();
}

fn wait_for_schema_migration(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let conn = open_with_memory_limits(path).unwrap();
        let version: String = conn
            .query_row(
                "SELECT value FROM schema_metadata WHERE key = 'version'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        if version == "5" {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "metrics database did not migrate to schema v5"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn daemon_remains_responsive_after_exhausted_metrics_migration() {
    let metrics_dir = tempfile::tempdir().unwrap();
    let metrics_path = metrics_dir.path().join("metrics.db");
    seed_version_4_metrics_db(&metrics_path);
    let metrics_path_str = metrics_path.to_string_lossy().to_string();

    let repo = TestRepo::new_with_daemon_env(&[(
        "GIT_AI_TEST_METRICS_DB_PATH",
        metrics_path_str.as_str(),
    )]);
    wait_for_schema_migration(&metrics_path);

    let file_path = repo.path().join("example.md");
    fs::write(&file_path, "Untracked line\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("example.md");
    file.assert_committed_lines(lines!["Untracked line".unattributed_human()]);

    std::thread::sleep(Duration::from_secs(7));
    repo.sync_daemon();

    fs::write(&file_path, "Untracked line\nHuman line\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "example.md"])
        .unwrap();
    repo.stage_all_and_commit("Human edit").unwrap();
    file.assert_committed_lines(lines![
        "Untracked line".unattributed_human(),
        "Human line".human(),
    ]);

    let conn = open_with_memory_limits(&metrics_path).unwrap();
    let terminal_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM metrics WHERE delivered_ts IS NULL AND attempts >= 6",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let retryable_index: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'metrics_retryable'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(terminal_rows, 20000);
    assert_eq!(retryable_index, 1);
}
