use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use chrono::{DateTime, Utc};
use git_ai::metrics::{
    PosEncoded, SessionEventValues, attrs::attr_pos, db::MetricsDatabase, types::MetricEventId,
};
use git_ai::streams::{StreamRecord, StreamsDatabase};
use git_ai::streams::{agent::Agent, agents::OpenCodeAgent, watermark::TimestampWatermark};
use serde_json::json;
use std::collections::BTreeSet;
use std::fs;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
enum StorageLocation {
    Override,
    Xdg,
    Home,
}

// The running daemon expires old metrics. Use one timestamp per fixture
// inside retention, but distinct from the file's modification time.
fn fixture_time_ms() -> i64 {
    (Utc::now().timestamp() - 86400) * 1000
}

fn assert_late_legacy_watermark_recovers(initially_empty: bool) {
    use git_ai::authorship::authorship_log_serialization::generate_session_id;
    use git_ai::streams::watermark::WatermarkType;

    let start_ms = fixture_time_ms();
    let storage = tempfile::tempdir().unwrap();
    let source_path = storage.path().join("opencode.db");
    let source = git_ai::sqlite::open_with_memory_limits(&source_path).unwrap();
    source.execute_batch(
        "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, model TEXT);
         CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
             type TEXT NOT NULL, seq INTEGER NOT NULL, time_created INTEGER NOT NULL,
             time_updated INTEGER NOT NULL, data TEXT NOT NULL);
         CREATE INDEX session_message_session_time_created_id_idx ON session_message(session_id, time_created, id);",
    ).unwrap();
    source
        .execute(
            "INSERT INTO session_v2 VALUES ('ses_late_legacy', NULL, ?1)",
            [json!({"providerID": "openai", "id": "gpt-5"}).to_string()],
        )
        .unwrap();
    let append_message = |index: i64| {
        source.execute(
            "INSERT INTO session_message VALUES (?1, 'ses_late_legacy', 'assistant', ?2, ?3, ?3, ?4)",
            rusqlite::params![format!("msg_{index}"), index + 1, start_ms + index,
                json!({"model": {"providerID": "openai", "id": "gpt-5"}, "content": []}).to_string()],
        ).unwrap();
    };
    // This message was already consumed by the older binary. Neither recovery
    // nor a subsequent daemon restart may reset progress and replay it.
    append_message(-1);
    if !initially_empty {
        append_message(0);
    }

    let metrics_path = storage.path().join("metrics.db");
    let daemon_env = [(
        "GIT_AI_TEST_METRICS_DB_PATH",
        metrics_path.to_str().unwrap(),
    )];
    let mut repo = TestRepo::new_with_daemon_env(&daemon_env);
    repo.patch_git_ai_config(|patch| patch.exclude_prompts_in_repositories = Some(vec![]));
    let path = repo.canonical_path().join("example.ts");
    fs::write(&path, "// baseline\n").unwrap();
    repo.stage_all_and_commit("Baseline").unwrap();
    repo.filename("example.ts")
        .assert_committed_lines(crate::lines!["// baseline".unattributed_human()]);

    let tracking_path = git_ai::daemon::DaemonConfig::from_home(&repo.daemon_home_path())
        .internal_dir
        .join("transcripts-db");
    let tracking = StreamsDatabase::open(&tracking_path).unwrap();
    let session_id = generate_session_id("ses_late_legacy", "opencode");
    let canonical_source = source_path.canonicalize().unwrap().display().to_string();
    // Simulate an older daemon writing a new stream after the current daemon
    // has opened the already-migrated database, as during rollback/re-upgrade.
    tracking
        .insert_stream(&StreamRecord {
            session_id: session_id.clone(),
            stream_kind: "transcript".into(),
            tool: "opencode".into(),
            stream_path: canonical_source.clone(),
            stream_format: "OpenCodeSqlite".into(),
            watermark_type: "Timestamp".into(),
            watermark_value: DateTime::<Utc>::from_timestamp_millis(start_ms)
                .unwrap()
                .to_rfc3339(),
            external_session_id: "ses_late_legacy".into(),
            external_parent_session_id: None,
            first_seen_at: start_ms / 1000,
            last_processed_at: 0,
            last_known_size: 0,
            last_modified: None,
            processing_errors: 0,
            last_error: None,
            repo_work_dir: Some(repo.canonical_path().display().to_string()),
        })
        .unwrap();

    let checkpoint = |repo: &TestRepo, event: &str| {
        let hook_input = json!({
            "hook_event_name": event, "session_id": "ses_late_legacy", "tool_use_id": "call_legacy",
            "cwd": repo.canonical_path(), "tool_name": "edit", "tool_input": {"path": path}
        })
        .to_string();
        repo.git_ai_with_env(
            &["checkpoint", "opencode", "--hook-input", &hook_input],
            &[(
                "GIT_AI_OPENCODE_STORAGE_PATH",
                storage.path().to_str().unwrap(),
            )],
        )
        .unwrap();
    };
    let wait_for_cursor = |expected: &str| {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let stream = tracking
                .get_stream(&session_id, "transcript", &canonical_source)
                .unwrap()
                .unwrap();
            assert_eq!(stream.processing_errors, 0, "{:?}", stream.last_error);
            if stream.last_processed_at > 0 && stream.watermark_value == expected {
                assert_eq!(stream.watermark_type, "TimestampCursor");
                let kind: WatermarkType = stream.watermark_type.parse().unwrap();
                kind.deserialize(&stream.watermark_value).unwrap();
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Stream did not advance to {expected}: {stream:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    };

    checkpoint(&repo, "PreToolUse");
    // OpenCode attaches its transcript source only to post-tool checkpoints.
    // A completed no-op edit triggers the first read without adding a message.
    checkpoint(&repo, "PostToolUse");
    let first = if initially_empty { "" } else { "msg_0" };
    wait_for_cursor(&format!("{start_ms}|{first}"));
    checkpoint(&repo, "PreToolUse");
    append_message(1);
    fs::write(&path, "// baseline\n// first edit\n").unwrap();
    checkpoint(&repo, "PostToolUse");
    repo.stage_all_and_commit("First edit after legacy stream")
        .unwrap();
    repo.filename("example.ts")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// first edit".ai()
        ]);
    wait_for_cursor(&format!("{}|msg_1", start_ms + 1));

    repo.sync_daemon();
    repo.git_ai(&["await", "--timeout", "60"]).unwrap();
    repo.restart_dedicated_daemon_with_env_for_test(&daemon_env);
    checkpoint(&repo, "PreToolUse");
    append_message(2);
    fs::write(&path, "// baseline\n// first edit\n// after restart\n").unwrap();
    checkpoint(&repo, "PostToolUse");
    repo.stage_all_and_commit("Edit after daemon restart")
        .unwrap();
    repo.filename("example.ts")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// first edit".ai(),
            "// after restart".ai()
        ]);
    wait_for_cursor(&format!("{}|msg_2", start_ms + 2));

    let expected: BTreeSet<_> = (usize::from(initially_empty)..=2)
        .map(|index| format!("msg_{index}"))
        .collect();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let metrics = MetricsDatabase::open_at_path(&metrics_path).unwrap();
        let records = metrics
            .get_metric_history(0, None, &[MetricEventId::SessionEvent as u16])
            .unwrap();
        let ids: Vec<_> = records
            .iter()
            .filter(|record| {
                record
                    .event
                    .attrs
                    .get(&attr_pos::EXTERNAL_SESSION_ID.to_string())
                    .and_then(|value| value.as_str())
                    == Some("ses_late_legacy")
            })
            .map(|record| {
                SessionEventValues::from_sparse(&record.event.values)
                    .external_event_id
                    .unwrap()
            })
            .collect();
        if ids.len() >= expected.len() {
            assert_eq!(
                ids.len(),
                expected.len(),
                "No historical replay or duplicates after restart"
            );
            assert_eq!(ids.into_iter().collect::<BTreeSet<_>>(), expected);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Transcript events missing after restart: {ids:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn test_opencode_late_legacy_watermark_nonempty_batch_and_restart() {
    assert_late_legacy_watermark_recovers(false);
}

#[test]
fn test_opencode_late_legacy_watermark_empty_batch_and_restart() {
    assert_late_legacy_watermark_recovers(true);
}

fn assert_opencode_v2_transcript_and_checkpoint(
    with_legacy_tables: bool,
    separate_parts: bool,
    message_count: usize,
    large_payloads: bool,
    storage_location: StorageLocation,
) {
    let start_ms = fixture_time_ms();
    let storage = tempfile::tempdir().unwrap();
    let opencode_root = match storage_location {
        StorageLocation::Home => storage.path().join(".local/share/opencode"),
        _ => storage.path().join("opencode"),
    };
    fs::create_dir_all(&opencode_root).unwrap();
    let db_path = opencode_root.join("opencode.db");
    if with_legacy_tables {
        fs::copy(
            crate::test_utils::fixture_path("opencode-sqlite/opencode.db"),
            &db_path,
        )
        .unwrap();
    }
    let conn = git_ai::sqlite::open_with_memory_limits(&db_path).unwrap();
    // Mirrors OpenCode v2.1.3/v2.2.5 session/sql.ts: id and type live outside
    // data; assistant content may be inline or in separate session_part rows.
    conn.execute_batch(
        "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, model TEXT);
         CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
             type TEXT NOT NULL, seq INTEGER NOT NULL, time_created INTEGER NOT NULL,
             time_updated INTEGER NOT NULL, data TEXT NOT NULL);
         CREATE UNIQUE INDEX session_message_session_seq_idx ON session_message(session_id, seq);
         CREATE INDEX session_message_session_type_seq_idx ON session_message(session_id, type, seq);
         CREATE INDEX session_message_session_time_created_id_idx ON session_message(session_id, time_created, id);",
    )
    .unwrap();
    // The selected model is optional until explicitly chosen. The assistant
    // records the model that actually produced its tool call.
    let selected_model =
        with_legacy_tables.then(|| json!({"providerID": "openai", "id": "gpt-5"}).to_string());
    conn.execute(
        "INSERT INTO session_v2 VALUES ('ses_v2', 'ses_parent', ?1)",
        [selected_model],
    )
    .unwrap();
    let mut message = json!({
        "agent": "build",
        "model": {"providerID": "openai", "id": "gpt-5"},
        "time": {"created": start_ms},
        "content": [{
            "type": "tool", "id": "call_v2", "name": "edit",
            "state": {"status": "completed", "input": {"path": "example.ts"},
                "content": [{"type": "text", "text": "Updated example.ts"}]},
            "time": {"created": start_ms}
        }]
    });
    let mut tool_part = message["content"][0].clone();
    let completed_tool_part = tool_part.clone();
    if separate_parts {
        tool_part["state"] = json!({
            "status": "running", "input": {"path": "example.ts"}, "metadata": {}
        });
        conn.execute_batch(
            "CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL,
             time_updated INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY (message_id, ordinal));",
        ).unwrap();
        conn.execute(
            "INSERT INTO session_part VALUES ('msg_v2', 'ses_v2', 0, 'tool', 'call_v2', ?1, ?1, ?2)",
            rusqlite::params![start_ms, tool_part.to_string()],
        ).unwrap();
        message["content"] = json!([]);
    }
    conn.execute(
        "INSERT INTO session_message VALUES ('msg_v2', 'ses_v2', 'assistant', 1, ?1, ?1, ?2)",
        rusqlite::params![start_ms, message.to_string()],
    )
    .unwrap();
    drop(conn);

    let metrics_path = storage.path().join("metrics.db");
    let mut repo = TestRepo::new_with_daemon_env(&[(
        "GIT_AI_TEST_METRICS_DB_PATH",
        metrics_path.to_str().unwrap(),
    )]);
    repo.patch_git_ai_config(|patch| patch.exclude_prompts_in_repositories = Some(vec![]));
    let path = repo.canonical_path().join("example.ts");
    fs::write(&path, "// baseline\n").unwrap();
    repo.stage_all_and_commit("Baseline").unwrap();
    let mut file = repo.filename("example.ts");
    file.assert_committed_lines(crate::lines!["// baseline".unattributed_human()]);

    let reader = OpenCodeAgent::new();
    let batch = reader
        .read_incremental(
            &db_path,
            Box::new(TimestampWatermark::new(DateTime::<Utc>::UNIX_EPOCH)),
            "ses_v2",
        )
        .unwrap();
    assert_eq!(
        batch.events.len(),
        1,
        "V2 messages must not be read from the empty legacy session"
    );
    assert_eq!(
        batch.events[0]["message"]["data"], message,
        "Preserve the native V2 transcript"
    );
    assert_eq!(batch.events[0]["message"]["type"], "assistant");
    assert_eq!(batch.events[0]["message"]["seq"], 1);
    if separate_parts {
        assert_eq!(batch.events[0]["parts"][0]["data"], tool_part);
        assert_eq!(batch.events[0]["parts"][0]["ordinal"], 0);
        assert_eq!(batch.events[0]["parts"][0]["call_id"], "call_v2");
    }
    assert_eq!(
        reader.extract_event_ids(&batch.events[0]),
        (Some("msg_v2".into()), None, Some("call_v2".into()))
    );
    let unchanged = reader
        .read_incremental(&db_path, batch.new_watermark, "ses_v2")
        .unwrap();
    assert!(unchanged.events.is_empty());
    if separate_parts {
        // OpenCode's projector advances the parent message timestamp in the
        // same transaction as its part update when a running tool completes.
        let completed_at = start_ms + 100;
        let mut completed_tool_part = completed_tool_part;
        completed_tool_part["time"]["completed"] = json!(completed_at);
        let mut conn = git_ai::sqlite::open_with_memory_limits(&db_path).unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "UPDATE session_message SET time_updated = ?1 WHERE id = 'msg_v2'",
            [completed_at],
        )
        .unwrap();
        tx.execute(
            "UPDATE session_part SET time_updated = ?1, data = ?2 WHERE message_id = 'msg_v2' AND ordinal = 0",
            rusqlite::params![completed_at, completed_tool_part.to_string()],
        )
        .unwrap();
        tx.commit().unwrap();
        drop(conn);

        let completed = reader
            .read_incremental(&db_path, unchanged.new_watermark, "ses_v2")
            .unwrap();
        assert_eq!(completed.events.len(), 1);
        assert_eq!(completed.events[0]["message"]["data"], message);
        assert_eq!(completed.events[0]["message"]["time_updated"], completed_at);
        assert_eq!(completed.events[0]["parts"][0]["data"], completed_tool_part);
        assert_eq!(
            completed.events[0]["parts"][0]["time_updated"],
            completed_at
        );
        assert_eq!(
            reader.extract_event_ids(&completed.events[0]),
            (Some("msg_v2".into()), None, Some("call_v2".into()))
        );
        assert!(
            reader
                .read_incremental(&db_path, completed.new_watermark, "ses_v2")
                .unwrap()
                .events
                .is_empty()
        );
    }
    if with_legacy_tables {
        let legacy = reader
            .read_incremental(
                &db_path,
                Box::new(TimestampWatermark::new(DateTime::<Utc>::UNIX_EPOCH)),
                "test-session-123",
            )
            .unwrap();
        assert!(
            !legacy.events.is_empty(),
            "V1 sessions in an upgraded database remain readable"
        );
        assert!(
            legacy
                .events
                .iter()
                .any(|event| event.get("parts").is_some())
        );
    }

    let mut expected_event_ids = BTreeSet::from(["msg_v2".to_string()]);
    if message_count > 1 {
        // A session can exceed the reader's 1000-row batch while many messages
        // share a millisecond. The daemon must persist the entire tied group.
        let mut conn = git_ai::sqlite::open_with_memory_limits(&db_path).unwrap();
        let tx = conn.transaction().unwrap();
        for index in 1..message_count {
            let id = format!("msg_v2_{index:04}");
            let payload_bytes = if large_payloads {
                if index == 1 {
                    6 * 1024 * 1024
                } else {
                    2 * 1024 * 1024
                }
            } else {
                0
            };
            let mut data = message.clone();
            if large_payloads && !separate_parts {
                // The budget counts UTF-8 bytes, not SQLite text characters.
                data["padding"] = json!("🦀".repeat(payload_bytes / 4));
            }
            tx.execute(
                "INSERT INTO session_message VALUES (?1, 'ses_v2', 'assistant', ?2, ?3, ?3, ?4)",
                rusqlite::params![id, index + 1, start_ms, data.to_string()],
            )
            .unwrap();
            if large_payloads && separate_parts {
                for ordinal in 0..payload_bytes / (64 * 1024) {
                    tx.execute(
                        "INSERT INTO session_part VALUES (?1, 'ses_v2', ?2, 'text', NULL, ?3, ?3, ?4)",
                        rusqlite::params![id, ordinal, start_ms,
                            json!({"type": "text", "padding": "x".repeat(64 * 1024)}).to_string()],
                    ).unwrap();
                }
            }
            expected_event_ids.insert(id);
        }
        tx.commit().unwrap();
    }

    if large_payloads {
        let mut watermark = reader.streams()[0]
            .watermark_type
            .create_initial_watermark();
        let mut seen = BTreeSet::new();
        let mut batches = 0;
        loop {
            let batch = reader
                .read_incremental(&db_path, watermark, "ses_v2")
                .unwrap();
            watermark = reader.streams()[0]
                .watermark_type
                .deserialize(&batch.new_watermark.serialize())
                .unwrap();
            if batch.events.is_empty() {
                break;
            }
            batches += 1;
            let bytes: usize = batch
                .events
                .iter()
                .map(|event| serde_json::to_vec(event).unwrap().len())
                .sum();
            assert!(
                bytes <= 4 * 1024 * 1024 || batch.events.len() == 1,
                "A batch must fit the byte budget, or contain exactly one complete oversized event: {} events, {bytes} bytes",
                batch.events.len()
            );
            for event in batch.events {
                let id = event["message"]["id"].as_str().unwrap();
                assert!(
                    seen.insert(id.to_string()),
                    "No duplicate messages while draining"
                );
                if id == "msg_v2" {
                    continue;
                }
                let expected_bytes = if id == "msg_v2_0001" {
                    6 * 1024 * 1024
                } else {
                    2 * 1024 * 1024
                };
                if separate_parts {
                    let parts = event["parts"].as_array().unwrap();
                    assert_eq!(parts.len(), expected_bytes / (64 * 1024));
                    for (ordinal, part) in parts.iter().enumerate() {
                        assert_eq!(part["ordinal"], ordinal);
                        assert_eq!(part["message_id"], id);
                        let padding = part["data"]["padding"].as_str().unwrap();
                        assert_eq!(padding.len(), 64 * 1024);
                        assert!(padding.bytes().all(|byte| byte == b'x'));
                    }
                } else {
                    let padding = event["message"]["data"]["padding"].as_str().unwrap();
                    assert_eq!(padding.len(), expected_bytes);
                    assert!(padding.chars().all(|character| character == '🦀'));
                }
            }
        }
        assert!(
            batches >= 3,
            "Large transcripts must drain through multiple batches"
        );
        assert_eq!(
            seen, expected_event_ids,
            "No message may be skipped by the byte budget"
        );
    }

    let checkpoint = |event: &str| {
        let hook_input = json!({
            "hook_event_name": event, "session_id": "ses_v2", "tool_use_id": "call_v2",
            "cwd": repo.canonical_path(), "tool_name": "edit", "tool_input": {"path": path}
        })
        .to_string();
        let envs = match storage_location {
            StorageLocation::Override => vec![(
                "GIT_AI_OPENCODE_STORAGE_PATH",
                opencode_root.to_str().unwrap(),
            )],
            StorageLocation::Xdg => vec![("XDG_DATA_HOME", storage.path().to_str().unwrap())],
            StorageLocation::Home => vec![
                ("XDG_DATA_HOME", ""),
                (
                    if cfg!(windows) { "USERPROFILE" } else { "HOME" },
                    storage.path().to_str().unwrap(),
                ),
            ],
        };
        repo.git_ai_with_env(
            &["checkpoint", "opencode", "--hook-input", &hook_input],
            &envs,
        )
        .unwrap();
    };
    checkpoint("PreToolUse");
    if with_legacy_tables {
        // Session.switchModel remains available while a tool runs. Its
        // ModelSelected projector changes the selection and appends a switch
        // message without changing the active assistant's recorded model.
        let mut conn = git_ai::sqlite::open_with_memory_limits(&db_path).unwrap();
        let tx = conn.transaction().unwrap();
        let selected = json!({"providerID": "openai", "id": "next-model"});
        tx.execute(
            "UPDATE session_v2 SET model = ?1 WHERE id = 'ses_v2'",
            [selected.to_string()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO session_message VALUES ('msg_model_selected', 'ses_v2', 'model-switched', ?1, ?2, ?2, ?3)",
            rusqlite::params![message_count + 1, start_ms + 1000,
                json!({"model": selected, "previous": {"providerID": "openai", "id": "gpt-5"}}).to_string()],
        )
        .unwrap();
        tx.commit().unwrap();
        expected_event_ids.insert("msg_model_selected".into());
    }
    fs::write(&path, "// baseline\n// V2 edit\n").unwrap();
    checkpoint("PostToolUse");
    let commit = repo.stage_all_and_commit("OpenCode V2 edit").unwrap();
    file.assert_committed_lines(crate::lines![
        "// baseline".unattributed_human(),
        "// V2 edit".ai()
    ]);
    let session = commit
        .authorship_log
        .metadata
        .sessions
        .values()
        .next()
        .unwrap();
    assert_eq!(
        session.agent_id.model, "gpt-5",
        "The active tool belongs to its producing assistant, even after a model selection change"
    );
    assert_eq!(session.agent_id.tool, "opencode");

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let metrics = MetricsDatabase::open_at_path(&metrics_path).unwrap();
        let records = metrics
            .get_metric_history(0, None, &[MetricEventId::SessionEvent as u16])
            .unwrap();
        let session_records: Vec<_> = records
            .iter()
            .filter(|record| {
                record
                    .event
                    .attrs
                    .get(&attr_pos::EXTERNAL_SESSION_ID.to_string())
                    .and_then(|v| v.as_str())
                    == Some("ses_v2")
            })
            .collect();
        if session_records.len() == expected_event_ids.len() {
            let event_ids: BTreeSet<_> = session_records
                .iter()
                .map(|record| {
                    SessionEventValues::from_sparse(&record.event.values)
                        .external_event_id
                        .unwrap()
                })
                .collect();
            assert_eq!(event_ids, expected_event_ids);
            let record = session_records
                .iter()
                .find(|record| {
                    SessionEventValues::from_sparse(&record.event.values)
                        .external_event_id
                        .as_deref()
                        == Some("msg_v2")
                })
                .unwrap();
            assert_eq!(
                i64::from(record.event.timestamp),
                start_ms / 1000,
                "Session events use the message creation time, not the database file time"
            );
            assert_eq!(
                record
                    .event
                    .attrs
                    .get(&attr_pos::EXTERNAL_PARENT_SESSION_ID.to_string())
                    .and_then(|v| v.as_str()),
                Some("ses_parent")
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "All V2 transcript messages should reach the daemon's session events: received {} of {}",
            session_records.len(),
            expected_event_ids.len()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn test_opencode_v2_transcript_checkpoint_and_parent() {
    assert_opencode_v2_transcript_and_checkpoint(false, false, 1, false, StorageLocation::Override);
}

#[test]
fn test_opencode_v2_active_tool_model_survives_selection_change() {
    assert_opencode_v2_transcript_and_checkpoint(true, false, 1, false, StorageLocation::Override);
}

#[test]
fn test_opencode_v2_transcript_with_separate_parts() {
    assert_opencode_v2_transcript_and_checkpoint(true, true, 1, false, StorageLocation::Override);
}

#[test]
fn test_opencode_v2_transcript_tied_timestamp_pagination() {
    assert_opencode_v2_transcript_and_checkpoint(
        false,
        false,
        1001,
        false,
        StorageLocation::Override,
    );
}

#[test]
fn test_opencode_v2_byte_budget_preserves_large_messages() {
    assert_opencode_v2_transcript_and_checkpoint(false, false, 4, true, StorageLocation::Override);
}

#[test]
fn test_opencode_v2_byte_budget_preserves_all_parts() {
    assert_opencode_v2_transcript_and_checkpoint(false, true, 4, true, StorageLocation::Override);
}

#[test]
fn test_opencode_message_timestamp_fallbacks() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let metadata = file.as_file().metadata().unwrap();
    let reader = OpenCodeAgent::new();
    let cases = [
        (
            json!({"message": {
                "time_created": 1_700_000_000_123_u64,
                "time_updated": 1_700_000_100_456_u64,
                "data": {"time": {"created": 1_600_000_000_000_u64}}
            }}),
            1_700_000_000,
        ),
        (
            json!({"message": {"data": {"time": {"created": 1_700_000_001_999_u64}}}}),
            1_700_000_001,
        ),
        (
            json!({"message": {
                "time_created": "invalid",
                "data": {"time": {"created": 1_700_000_002_000_u64}}
            }}),
            1_700_000_002,
        ),
        (json!({"timestamp": "2023-11-14T22:13:23Z"}), 1_700_000_003),
    ];
    for (event, expected) in cases {
        for is_first_event in [true, false] {
            assert_eq!(
                reader.extract_event_timestamp(&event, &metadata, is_first_event),
                expected,
                "Unexpected message timestamp for {event}"
            );
        }
    }
    let missing_timestamp = json!({"message": {"data": {}}});
    for is_first_event in [true, false] {
        assert_eq!(
            reader.extract_event_timestamp(&missing_timestamp, &metadata, is_first_event),
            git_ai::streams::agent::file_time_fallback(&metadata, is_first_event),
            "Messages without a creation time retain the file metadata fallback"
        );
    }
}

#[test]
#[serial_test::serial]
fn test_opencode_v2_xdg_data_home_preserves_model_and_transcript() {
    // Other OpenCode tests temporarily set the process-wide storage override.
    assert_opencode_v2_transcript_and_checkpoint(false, true, 1, false, StorageLocation::Xdg);
}

#[test]
#[serial_test::serial]
fn test_opencode_v2_empty_xdg_data_home_uses_native_home_directory() {
    assert_opencode_v2_transcript_and_checkpoint(false, true, 1, false, StorageLocation::Home);
}
