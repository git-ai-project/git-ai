use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::{DaemonTestScope, TestRepo};
use crate::test_utils::{
    codex_checkpoint, committed_metric_for_commit, isolated_metrics_db_path, sparse_str, sparse_u64,
};
use git_ai::daemon::{ControlRequest, TelemetryEnvelope, send_control_request};
use git_ai::metrics::events::committed_pos;
use git_ai::sqlite::open_with_memory_limits;
use std::fs;
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn looks_like_patch_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.chars().all(|c| c.is_ascii_hexdigit())
}

#[test]
fn new_metrics_db_vacuums_and_prunes_delivered_and_pending_rows_after_seven_days() {
    let (_dir, source) = isolated_metrics_db_path();
    let repo = TestRepo::new_with_daemon_env(&[
        ("GIT_AI_TEST_METRICS_DB_PATH", &source),
        ("GIT_AI_METRICS_RETENTION_DAYS", "7"),
    ]);
    let mut file = repo.filename("metrics.txt");
    file.set_contents(lines!["initial".unattributed_human()]);
    repo.stage_all_and_commit("Initial metric").unwrap();
    file.assert_committed_lines(lines!["initial".unattributed_human()]);

    let db = open_with_memory_limits(&source).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "auto_vacuum", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    db.execute_batch(
        "INSERT INTO metrics (event_json, event_ts, delivered_ts, external_event_id) VALUES
          ('{}', unixepoch() - 8*86400, unixepoch(), 'old-delivered'),
          ('{}', unixepoch() - 8*86400, NULL, 'old-pending'),
          ('{}', unixepoch() - 6*86400, NULL, 'recent-pending');
         DELETE FROM schema_metadata WHERE key = 'metrics_last_prune_ts';",
    )
    .unwrap();
    let file_path = repo.path().join("generated.txt");
    codex_checkpoint(
        &repo,
        &file_path,
        "retention",
        "PreToolUse",
        "retention-tool",
    );
    fs::write(&file_path, "AI change\n").unwrap();
    codex_checkpoint(
        &repo,
        &file_path,
        "retention",
        "PostToolUse",
        "retention-tool",
    );
    let commit = repo
        .stage_all_and_commit("Trigger metrics pruning")
        .unwrap();
    repo.filename("generated.txt")
        .assert_committed_lines(lines!["AI change".ai()]);
    committed_metric_for_commit(&source, &commit.commit_sha);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM metrics WHERE external_event_id LIKE 'old-%'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM metrics WHERE external_event_id = 'recent-pending'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn metrics_db_compact_requires_daemon_and_leaves_database_untouched() {
    let (_dir, source) = isolated_metrics_db_path();
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    drop(
        git_ai::metrics::db::MetricsDatabase::open_at_path(std::path::Path::new(&source)).unwrap(),
    );
    let db = open_with_memory_limits(&source).unwrap();
    db.execute_batch(
        "INSERT INTO metrics (event_json, event_ts) VALUES ('{}', unixepoch() - 400*86400);",
    )
    .unwrap();
    drop(db);
    let before = fs::read(&source).unwrap();

    let result = repo.git_ai_with_env_without_pre_sync_for_test(
        &["metrics-db", "compact"],
        &[("GIT_AI_TEST_METRICS_DB_PATH", &source)],
    );

    assert!(result.unwrap_err().contains("git-ai bg start"));
    assert!(fs::read(&source).unwrap() == before);
}

#[test]
fn metrics_db_compact_preserves_rows_when_retention_config_is_unreadable() {
    let (_dir, source) = isolated_metrics_db_path();
    drop(
        git_ai::metrics::db::MetricsDatabase::open_at_path(std::path::Path::new(&source)).unwrap(),
    );
    let db = open_with_memory_limits(&source).unwrap();
    db.execute_batch(
        "INSERT INTO metrics (event_json, event_ts) VALUES ('{}', unixepoch() - 400*86400);
         INSERT OR REPLACE INTO schema_metadata VALUES ('metrics_last_prune_ts', unixepoch());",
    )
    .unwrap();
    let repo = TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", &source)]);
    let config = repo.test_home_path().join(".git-ai/config.json");
    fs::write(config, r#"{"metrics_retention_days": 730"#).unwrap();

    let result = repo.git_ai_with_env_without_pre_sync_for_test(
        &["metrics-db", "compact"],
        &[("GIT_AI_TEST_METRICS_DB_PATH", &source)],
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM metrics", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert!(result.unwrap_err().contains("Failed to parse config file"));
}

#[test]
fn metrics_db_compact_applies_retention_to_legacy_db_and_preserves_note() {
    let (_dir, source) = isolated_metrics_db_path();
    let db = open_with_memory_limits(&source).unwrap();
    db.execute_batch(
        "PRAGMA auto_vacuum=NONE; CREATE TABLE legacy (id INTEGER); DROP TABLE legacy; VACUUM;",
    )
    .unwrap();
    drop(db);
    drop(
        git_ai::metrics::db::MetricsDatabase::open_at_path(std::path::Path::new(&source)).unwrap(),
    );
    let db = open_with_memory_limits(&source).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "auto_vacuum", |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.execute_batch(
        "INSERT INTO metrics (event_json, event_ts, delivered_ts) VALUES
          (hex(zeroblob(524288)), unixepoch() - 8*86400, unixepoch()),
          (hex(zeroblob(524288)), unixepoch() - 8*86400, NULL),
          ('{}', unixepoch() - 6*86400, NULL);
         INSERT OR REPLACE INTO schema_metadata VALUES ('metrics_last_prune_ts', unixepoch());",
    )
    .unwrap();
    drop(db);
    let before = fs::metadata(&source).unwrap().len();
    let repo = TestRepo::new_with_daemon_env(&[
        ("GIT_AI_TEST_METRICS_DB_PATH", &source),
        ("GIT_AI_METRICS_RETENTION_DAYS", "7"),
    ]);
    let mut file = repo.filename("tracked.txt");
    file.set_contents(lines!["already attributed".ai()]);
    let commit = repo.stage_all_and_commit("Tracked").unwrap();
    let note = repo.read_authorship_note(&commit.commit_sha).unwrap();
    file.assert_committed_lines(lines!["already attributed".ai()]);
    repo.git_ai(&["metrics-db", "compact"]).unwrap();
    assert!(fs::metadata(&source).unwrap().len() < before / 2);
    let db = open_with_memory_limits(&source).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "auto_vacuum", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.pragma_query_value(None, "quick_check", |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(
        db.query_row(
            "SELECT event_json FROM metrics WHERE event_json = '{}'",
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "{}"
    );
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM metrics WHERE event_ts < unixepoch() - 5*86400",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(repo.read_authorship_note(&commit.commit_sha), Some(note));
}

#[test]
fn metrics_db_compact_via_daemon_uses_and_reports_daemon_retention() {
    let (_dir, source) = isolated_metrics_db_path();
    drop(
        git_ai::metrics::db::MetricsDatabase::open_at_path(std::path::Path::new(&source)).unwrap(),
    );
    let db = open_with_memory_limits(&source).unwrap();
    db.execute_batch(
        "INSERT INTO metrics (event_json, event_ts) VALUES ('{}', unixepoch() - 400*86400);
         INSERT OR REPLACE INTO schema_metadata VALUES ('metrics_last_prune_ts', unixepoch());",
    )
    .unwrap();
    drop(db);
    let repo = TestRepo::new_with_daemon_env(&[
        ("GIT_AI_TEST_METRICS_DB_PATH", &source),
        ("GIT_AI_METRICS_RETENTION_DAYS", "730"),
    ]);
    let output = repo
        .git_ai_with_env_without_pre_sync_for_test(
            &["metrics-db", "compact"],
            &[("GIT_AI_METRICS_RETENTION_DAYS", "365")],
        )
        .unwrap();
    assert!(output.contains("Deleted 0 expired event(s)."), "{output}");
    assert!(output.contains("Retention: 730 days."), "{output}");
    let db = open_with_memory_limits(&source).unwrap();
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM metrics", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn metrics_db_compact_via_daemon_persists_events_submitted_during_maintenance() {
    let (dir, source) = isolated_metrics_db_path();
    let db = open_with_memory_limits(&source).unwrap();
    db.execute_batch("CREATE TABLE legacy (id INTEGER); DROP TABLE legacy;")
        .unwrap();
    drop(db);
    drop(
        git_ai::metrics::db::MetricsDatabase::open_at_path(std::path::Path::new(&source)).unwrap(),
    );
    let db = open_with_memory_limits(&source).unwrap();
    db.execute_batch(
        "INSERT INTO metrics (event_json, event_ts) VALUES
          (hex(zeroblob(2097152)), unixepoch() - 8*86400);
         INSERT OR REPLACE INTO schema_metadata VALUES ('metrics_last_prune_ts', unixepoch());",
    )
    .unwrap();
    drop(db);
    let before = fs::metadata(&source).unwrap().len();
    let repo = TestRepo::new_with_daemon_env(&[
        ("GIT_AI_TEST_METRICS_DB_PATH", &source),
        (
            "GIT_AI_TEST_METRICS_COMPACT_BARRIER",
            dir.path().to_str().unwrap(),
        ),
    ]);
    repo.git_ai(&["config", "set", "metrics_retention_days", "7"])
        .unwrap();

    let cli_db = dir.path().join("must-not-open");
    let mut compact = repo
        .git_ai_command_without_pre_sync_for_test(
            &["metrics-db", "compact"],
            &[("GIT_AI_TEST_METRICS_DB_PATH", cli_db.to_str().unwrap())],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = dir.path().join("compact-started");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !started.exists() {
        if compact.try_wait().unwrap().is_some() {
            let output = compact.wait_with_output().unwrap();
            panic!(
                "compact exited without reaching the daemon worker: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert!(Instant::now() < deadline, "daemon compaction did not start");
        std::thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(fs::metadata(format!("{source}-wal")).unwrap().len(), 0);

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let event =
        serde_json::from_value(serde_json::json!({"t": ts, "e": 1, "v": {}, "a": {}})).unwrap();
    let request = ControlRequest::SubmitTelemetry {
        envelopes: vec![TelemetryEnvelope::Metrics {
            events: vec![event],
        }],
    };
    const BATCHES: usize = 300;
    for _ in 0..BATCHES {
        let response = send_control_request(&repo.daemon_control_socket_path(), &request).unwrap();
        assert!(response.ok, "{:?}", response.error);
    }
    fs::write(dir.path().join("compact-release"), []).unwrap();
    let output = compact.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Deleted 1 expired event(s)."));
    assert!(!cli_db.exists());
    assert!(fs::metadata(&source).unwrap().len() < before / 2);
    let db = open_with_memory_limits(&source).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM metrics WHERE event_ts = ?1",
            [ts],
            |row| row.get::<_, usize>(0)
        )
        .unwrap(),
        BATCHES
    );
    assert_eq!(
        db.pragma_query_value(None, "auto_vacuum", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        db.pragma_query_value(None, "quick_check", |row| row.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
}

#[test]
fn committed_metric_includes_git_author_commit_timestamps_and_patch_id() {
    let (_metrics_db_dir, metrics_db_path) = isolated_metrics_db_path();
    let repo =
        TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", metrics_db_path.as_str())]);

    let file_path = repo.path().join("generated.txt");
    fs::write(&file_path, "base\n").unwrap();
    repo.stage_all_and_commit("Initial commit")
        .expect("initial commit should succeed");

    codex_checkpoint(
        &repo,
        &file_path,
        "metric-metadata-session",
        "PreToolUse",
        "tool-use-metric-metadata",
    );
    fs::write(&file_path, "base\nai line\n").unwrap();
    codex_checkpoint(
        &repo,
        &file_path,
        "metric-metadata-session",
        "PostToolUse",
        "tool-use-metric-metadata",
    );

    let commit = repo
        .stage_all_and_commit_with_env(
            "AI commit with deterministic dates",
            &[
                ("GIT_AUTHOR_DATE", "2030-01-03T00:00:00Z"),
                ("GIT_COMMITTER_DATE", "2030-01-03T00:00:42Z"),
            ],
        )
        .expect("AI commit should succeed");

    let expected_times = repo
        .git(&["show", "-s", "--format=%at%x00%ct", &commit.commit_sha])
        .expect("commit timestamps should be readable");
    let mut parts = expected_times.trim().split('\0');
    let expected_author_ts = parts
        .next()
        .expect("author ts")
        .parse::<u64>()
        .expect("author ts should parse");
    let expected_commit_ts = parts
        .next()
        .expect("commit ts")
        .parse::<u64>()
        .expect("commit ts should parse");

    let event = committed_metric_for_commit(&metrics_db_path, &commit.commit_sha);
    assert_eq!(
        sparse_u64(&event.values, committed_pos::AUTHOR_TS),
        Some(expected_author_ts)
    );
    assert_eq!(
        sparse_u64(&event.values, committed_pos::COMMIT_TS),
        Some(expected_commit_ts)
    );
    let patch_id = sparse_str(&event.values, committed_pos::PATCH_ID).expect("patch id");
    assert!(looks_like_patch_id(patch_id), "patch_id={patch_id}");
    assert_eq!(
        event.values.get(&committed_pos::COMMIT_SOURCE.to_string()),
        Some(&serde_json::Value::Null),
        "traced commits record a null commit_source"
    );

    let mut file = repo.filename("generated.txt");
    file.assert_committed_lines(lines!["base".unattributed_human(), "ai line".ai()]);
}
