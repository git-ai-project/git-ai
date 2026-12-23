//! Hermes Agent implementation (SQLite `state.db`).
//!
//! Hermes keeps every session of a home in one `state.db`. The reader returns
//! the `messages` rows of one session, ordered by their AUTOINCREMENT `id`,
//! which is also the watermark. Hermes is not asked for the model or the
//! parent session: the checkpoint hook carries both.

use crate::streams::agent::{Agent, PathResolverKind, StreamDescriptor};
use crate::streams::agents::opencode::{
    BATCH_SOURCE_BYTES, ROW_OVERHEAD_BYTES, open_sqlite_readonly,
};
use crate::streams::sweep::{DiscoveredSession, StreamFormat, SweepStrategy};
use crate::streams::types::{StreamBatch, StreamError};
use crate::streams::watermark::{RecordIndexWatermark, WatermarkStrategy};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension};
use std::path::Path;
use std::time::Duration;

/// Oldest `schema_version` that the reader accepts. Hermes adds columns
/// without a version bump, so a store at this version or later is read only
/// where the column probe also passes.
const MIN_SCHEMA_VERSION: i64 = 32;

/// The `messages` columns that the reader selects, in the order of `read_rows`.
const MESSAGE_COLUMNS: &str =
    "id, session_id, role, content, tool_call_id, tool_calls, tool_name, timestamp, message_uid";

/// Hermes agent that reads one session from a Hermes `state.db`.
pub struct HermesAgent {
    batch_size: usize,
}

impl HermesAgent {
    pub fn new() -> Self {
        Self { batch_size: 1000 }
    }

    #[cfg(test)]
    pub fn with_batch_size(batch_size: usize) -> Self {
        Self { batch_size }
    }
}

impl Default for HermesAgent {
    fn default() -> Self {
        Self::new()
    }
}

fn fatal(what: &str, error: impl std::fmt::Display) -> StreamError {
    StreamError::Fatal {
        message: format!("{what}: {error}"),
    }
}

/// Refuse a store that is too old, or that lacks a column the reader selects.
fn check_store(conn: &Connection) -> Result<(), StreamError> {
    let version: Option<i64> = conn
        .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|e| fatal("Hermes state.db has no readable schema_version table", e))?;
    match version {
        Some(version) if version >= MIN_SCHEMA_VERSION => {}
        Some(version) => {
            return Err(StreamError::Fatal {
                message: format!(
                    "Hermes state.db schema version {version} is older than the supported \
                     minimum {MIN_SCHEMA_VERSION}"
                ),
            });
        }
        None => {
            return Err(StreamError::Fatal {
                message: "Hermes state.db schema_version table holds no version".to_string(),
            });
        }
    }
    conn.prepare(&format!("SELECT {MESSAGE_COLUMNS} FROM messages LIMIT 0"))
        .map(drop)
        .map_err(|e| {
            fatal(
                "Hermes state.db messages table lacks a column the reader needs",
                e,
            )
        })
}

/// The highest `id` of the next batch. Only ids and byte sizes are read here:
/// `octet_length` does not load overflow pages, so rows past the bound are
/// never loaded. A single oversized row is returned alone, never truncated.
fn last_id_within_batch_bytes(
    conn: &Connection,
    session_id: &str,
    after_id: i64,
    limit: usize,
) -> Result<Option<i64>, StreamError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT id, COALESCE(octet_length(content), 0) \
             + COALESCE(octet_length(tool_calls), 0) \
             + COALESCE(octet_length(tool_call_id), 0) \
             + COALESCE(octet_length(message_uid), 0) + {ROW_OVERHEAD_BYTES} \
             FROM messages WHERE session_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3"
        ))
        .map_err(|e| fatal("Failed to prepare Hermes transcript sizes", e))?;
    let rows = stmt
        .query_map(rusqlite::params![session_id, after_id, limit], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, u64>(1)?))
        })
        .map_err(|e| fatal("Failed to read Hermes transcript sizes", e))?;

    let mut last_id = None;
    let mut bytes = 0_u64;
    for row in rows {
        let (id, size) = row.map_err(|e| fatal("Failed to read Hermes transcript sizes", e))?;
        if last_id.is_some() && bytes.saturating_add(size) > BATCH_SOURCE_BYTES {
            break;
        }
        bytes = bytes.saturating_add(size);
        last_id = Some(id);
        if bytes >= BATCH_SOURCE_BYTES {
            break;
        }
    }
    Ok(last_id)
}

/// A text cell. Hermes binds bytes unchanged, so a text column can hold a BLOB
/// (and SQLite keeps the type it was given): decode it as UTF-8, lossy where
/// it is not valid, so that one such cell does not stop the session's stream.
fn text_cell(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Null => None,
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        ValueRef::Integer(number) => Some(number.to_string()),
        ValueRef::Real(number) => Some(number.to_string()),
    })
}

/// Hermes marks structured (multimodal) content with this prefix before its JSON.
const CONTENT_JSON_PREFIX: &str = "\0json:";

/// `content` as Hermes's own reader returns it: the JSON after the marker, or
/// the text as stored where there is no marker or the JSON does not parse.
fn decode_content(text: String) -> serde_json::Value {
    text.strip_prefix(CONTENT_JSON_PREFIX)
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or(serde_json::Value::String(text))
}

/// A row as an event. `tool_calls` is parsed (Hermes stores it as JSON text) and
/// kept as text where it does not parse. `content` is decoded by
/// `decode_content`. `timestamp` is in milliseconds, which is the form the
/// stream worker reads.
fn read_rows(
    conn: &Connection,
    session_id: &str,
    after_id: i64,
    last_id: i64,
) -> Result<Vec<serde_json::Value>, StreamError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages \
             WHERE session_id = ?1 AND id > ?2 AND id <= ?3 ORDER BY id"
        ))
        .map_err(|e| fatal("Failed to prepare Hermes message query", e))?;
    let rows = stmt
        .query_map(rusqlite::params![session_id, after_id, last_id], |row| {
            let tool_calls = text_cell(row, 5)?
                .map(|text| serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)));
            let timestamp_millis = (row.get::<_, f64>(7)? * 1000.0).round() as u64;
            Ok(serde_json::json!({
                "id": row.get::<_, i64>(0)?,
                "session_id": row.get::<_, String>(1)?,
                "role": text_cell(row, 2)?.unwrap_or_default(),
                "content": text_cell(row, 3)?.map(decode_content),
                "tool_call_id": text_cell(row, 4)?,
                "tool_calls": tool_calls,
                "tool_name": text_cell(row, 6)?,
                "timestamp": timestamp_millis,
                "message_uid": text_cell(row, 8)?,
            }))
        })
        .map_err(|e| fatal("Failed to query Hermes messages", e))?;
    rows.map(|row| row.map_err(|e| fatal("Failed to read Hermes message row", e)))
        .collect()
}

impl Agent for HermesAgent {
    fn batch_size_hint(&self) -> usize {
        self.batch_size
    }

    fn sweep_strategy(&self) -> SweepStrategy {
        SweepStrategy::Periodic(Duration::from_secs(30 * 60))
    }

    fn discover_sessions(&self) -> Result<Vec<DiscoveredSession>, StreamError> {
        // Discovery comes from presets, not sweep.
        Ok(Vec::new())
    }

    fn read_incremental(
        &self,
        path: &Path,
        watermark: Box<dyn WatermarkStrategy>,
        session_id: &str,
    ) -> Result<StreamBatch, StreamError> {
        let Some(&RecordIndexWatermark(after_id)) =
            watermark.as_any().downcast_ref::<RecordIndexWatermark>()
        else {
            return Err(StreamError::Fatal {
                message: format!(
                    "Hermes reader requires RecordIndexWatermark, got incompatible type for session {session_id}"
                ),
            });
        };
        let after_row = i64::try_from(after_id).unwrap_or(i64::MAX);

        // One snapshot for the check and both selections.
        let conn = open_sqlite_readonly(path)?;
        let snapshot = conn
            .unchecked_transaction()
            .map_err(|e| fatal("Failed to start Hermes read snapshot", e))?;
        check_store(&snapshot)?;
        let Some(last_id) =
            last_id_within_batch_bytes(&snapshot, session_id, after_row, self.batch_size)?
        else {
            return Ok(StreamBatch {
                events: Vec::new(),
                new_watermark: watermark,
            });
        };
        let events = read_rows(&snapshot, session_id, after_row, last_id)?;
        snapshot
            .commit()
            .map_err(|e| fatal("Failed to finish Hermes read snapshot", e))?;

        Ok(StreamBatch {
            events,
            new_watermark: Box::new(RecordIndexWatermark::new(last_id as u64)),
        })
    }

    fn extract_event_ids(
        &self,
        event: &serde_json::Value,
    ) -> (Option<String>, Option<String>, Option<String>) {
        let non_empty_str = |value: Option<&serde_json::Value>| {
            value
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(String::from)
        };
        let event_id = non_empty_str(event.get("message_uid")).or_else(|| {
            event
                .get("id")
                .and_then(|v| v.as_i64())
                .map(|id| id.to_string())
        });
        let tool_use_id = non_empty_str(event.get("tool_call_id")).or_else(|| {
            event
                .get("tool_calls")?
                .as_array()?
                .iter()
                .find_map(|call| non_empty_str(call.get("id")))
        });
        (event_id, None, tool_use_id)
    }

    fn extract_event_timestamp(
        &self,
        event: &serde_json::Value,
        file_meta: &std::fs::Metadata,
        is_first_event: bool,
    ) -> u32 {
        crate::daemon::stream_worker::extract_event_timestamp(event)
            .unwrap_or_else(|| crate::streams::agent::file_time_fallback(file_meta, is_first_event))
    }

    fn streams(&self) -> Vec<StreamDescriptor> {
        let format = StreamFormat::HermesSqlite;
        vec![StreamDescriptor {
            stream_kind: "transcript",
            format,
            watermark_type: format.watermark_type(),
            path_resolver: PathResolverKind::Identity,
            shared: false,
            watermark_type_resolver: None,
            format_resolver: None,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::agent::{get_agent, get_all_agents};
    use crate::streams::agents::opencode::BATCH_SOURCE_BYTES;
    use crate::streams::watermark::WatermarkType;
    use rusqlite::{Connection, params};
    use serde_json::{Value, json};
    use std::path::PathBuf;

    const SCHEMA: &str = include_str!("../../../tests/fixtures/hermes-state/schema.sql");

    /// A `state.db` built from the Hermes schema, with the given version row.
    fn create_store(dir: &Path, version: i64) -> (PathBuf, Connection) {
        let path = dir.join("state.db");
        let conn = crate::sqlite::open_with_memory_limits(&path).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO schema_version (version) VALUES (?1)",
            [version],
        )
        .unwrap();
        (path, conn)
    }

    /// One `messages` row, as Hermes writes it. Returns the row id.
    #[allow(clippy::too_many_arguments)]
    fn add_message(
        conn: &Connection,
        session: &str,
        role: &str,
        content: Option<&str>,
        tool_calls: Option<&str>,
        tool_call_id: Option<&str>,
        uid: Option<&str>,
        timestamp: f64,
    ) -> i64 {
        conn.execute(
            "INSERT INTO sessions (id, source, started_at) VALUES (?1, 'cli', 0) \
             ON CONFLICT(id) DO NOTHING",
            [session],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO messages \
             (session_id, role, content, tool_calls, tool_call_id, tool_name, timestamp, message_uid) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                session,
                role,
                content,
                tool_calls,
                tool_call_id,
                tool_call_id.map(|_| "write_file"),
                timestamp,
                uid
            ],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn say(conn: &Connection, session: &str, content: &str) -> i64 {
        add_message(conn, session, "user", Some(content), None, None, None, 1.0)
    }

    fn resume_from(agent: &HermesAgent, serialized: &str) -> Box<dyn WatermarkStrategy> {
        agent.streams()[0]
            .watermark_type
            .deserialize(serialized)
            .unwrap()
    }

    fn initial_watermark(agent: &HermesAgent) -> Box<dyn WatermarkStrategy> {
        resume_from(agent, "0")
    }

    /// One batch, with the watermark taken through the worker's save and load.
    fn read_batch(
        agent: &HermesAgent,
        path: &Path,
        watermark: Box<dyn WatermarkStrategy>,
        session: &str,
    ) -> (Vec<Value>, Box<dyn WatermarkStrategy>) {
        let batch = agent.read_incremental(path, watermark, session).unwrap();
        let resumed = resume_from(agent, &batch.new_watermark.serialize());
        (batch.events, resumed)
    }

    fn drain(agent: &HermesAgent, path: &Path, session: &str) -> Vec<Vec<Value>> {
        let mut batches = Vec::new();
        let mut watermark = initial_watermark(agent);
        loop {
            let (events, next) = read_batch(agent, path, watermark, session);
            watermark = next;
            if events.is_empty() {
                return batches;
            }
            batches.push(events);
        }
    }

    fn ids(events: &[Value]) -> Vec<i64> {
        events.iter().map(|e| e["id"].as_i64().unwrap()).collect()
    }

    fn unsupported_reason(path: &Path, session: &str) -> String {
        let agent = HermesAgent::new();
        match agent.read_incremental(path, initial_watermark(&agent), session) {
            Err(StreamError::Fatal { message }) => message,
            Err(other) => panic!("expected a Fatal error, got {other:?}"),
            Ok(batch) => panic!("expected a Fatal error, read {} events", batch.events.len()),
        }
    }

    #[test]
    fn test_hermes_agent_is_registered_for_transcript_streaming() {
        let agent = get_agent("hermes").expect("hermes agent registered");
        let streams = agent.streams();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].format, StreamFormat::HermesSqlite);
        assert_eq!(streams[0].watermark_type, WatermarkType::RecordIndex);
        assert!(get_all_agents().iter().any(|(name, _)| name == "hermes"));
        assert_eq!(
            agent.sweep_strategy(),
            SweepStrategy::Periodic(Duration::from_secs(30 * 60))
        );
        assert!(agent.discover_sessions().unwrap().is_empty());
    }

    #[test]
    fn test_read_incremental_returns_session_rows_in_order_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = create_store(dir.path(), 33);
        let calls = r#"[{"id":"call_1","type":"function","function":{"name":"write_file","arguments":"{}"}}]"#;
        let a1 = say(&conn, "sess-a", "make a file");
        let b1 = say(&conn, "sess-b", "other session");
        let a2 = add_message(
            &conn,
            "sess-a",
            "assistant",
            None,
            Some(calls),
            None,
            Some("uid-a2"),
            1700000123.456,
        );
        let b2 = say(&conn, "sess-b", "still other");
        let a3 = add_message(
            &conn,
            "sess-a",
            "tool",
            Some("done"),
            None,
            Some("call_1"),
            None,
            2.0,
        );

        let agent = HermesAgent::with_batch_size(2);
        let (first, watermark) = read_batch(&agent, &path, initial_watermark(&agent), "sess-a");
        assert_eq!(ids(&first), vec![a1, a2]);
        assert_eq!(first[0]["session_id"], "sess-a");
        assert_eq!(first[0]["role"], "user");
        assert_eq!(first[0]["content"], "make a file");
        assert_eq!(first[1]["role"], "assistant");
        assert_eq!(first[1]["content"], Value::Null);
        assert_eq!(first[1]["message_uid"], "uid-a2");
        assert_eq!(first[1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(first[1]["timestamp"], json!(1700000123456_u64));

        let (second, watermark) = read_batch(&agent, &path, watermark, "sess-a");
        assert_eq!(ids(&second), vec![a3]);
        assert_eq!(second[0]["tool_call_id"], "call_1");
        assert_eq!(second[0]["tool_name"], "write_file");
        assert_eq!(second[0]["content"], "done");

        let (none, watermark) = read_batch(&agent, &path, watermark, "sess-a");
        assert!(none.is_empty());

        let a4 = say(&conn, "sess-a", "one more");
        let b3 = say(&conn, "sess-b", "later");
        let (appended, watermark) = read_batch(&agent, &path, watermark, "sess-a");
        assert_eq!(ids(&appended), vec![a4]);
        let (none, _) = read_batch(&agent, &path, watermark, "sess-a");
        assert!(none.is_empty());

        let other: Vec<i64> = drain(&agent, &path, "sess-b")
            .iter()
            .flat_map(|batch| ids(batch))
            .collect();
        assert_eq!(other, vec![b1, b2, b3]);
    }

    /// Store bytes in one cell of a row, as Hermes does where it binds bytes.
    fn set_blob(conn: &Connection, id: i64, column: &str, bytes: &[u8]) {
        conn.execute(
            &format!("UPDATE messages SET {column} = ?1 WHERE id = ?2"),
            params![bytes, id],
        )
        .unwrap();
    }

    #[test]
    fn test_read_incremental_reads_a_blob_content_row_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = create_store(dir.path(), 33);
        let before = say(&conn, "s", "before");
        let valid = say(&conn, "s", "placeholder");
        set_blob(&conn, valid, "content", "bytes ✓".as_bytes());
        let invalid = say(&conn, "s", "placeholder");
        set_blob(&conn, invalid, "content", &[b'o', b'k', 0xff, b'!']);
        let after = say(&conn, "s", "after");

        let events: Vec<Value> = drain(&HermesAgent::new(), &path, "s").concat();
        assert_eq!(ids(&events), [before, valid, invalid, after]);
        assert_eq!(events[0]["content"], "before");
        assert_eq!(events[1]["content"], "bytes ✓");
        assert_eq!(events[2]["content"], "ok\u{fffd}!");
        assert_eq!(events[3]["content"], "after");
    }

    #[test]
    fn test_read_incremental_reads_blob_cells_of_every_text_column_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = create_store(dir.path(), 33);
        let id = say(&conn, "s", "placeholder");
        for (column, bytes) in [
            ("role", &b"assistant"[..]),
            ("tool_call_id", b"call_1"),
            ("tool_calls", br#"[{"id":"call_1"}]"#),
            ("tool_name", b"write_file"),
            ("message_uid", b"uid-1"),
        ] {
            set_blob(&conn, id, column, bytes);
        }

        let events: Vec<Value> = drain(&HermesAgent::new(), &path, "s").concat();
        assert_eq!(ids(&events), [id]);
        assert_eq!(events[0]["role"], "assistant");
        assert_eq!(events[0]["tool_call_id"], "call_1");
        assert_eq!(events[0]["tool_calls"][0]["id"], "call_1");
        assert_eq!(events[0]["tool_name"], "write_file");
        assert_eq!(events[0]["message_uid"], "uid-1");
    }

    #[test]
    fn test_read_incremental_decodes_json_prefixed_content() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = create_store(dir.path(), 33);
        let parts = r#"[{"type":"text","text":"look"},{"type":"image_url"}]"#;
        let structured = say(&conn, "s", &format!("\0json:{parts}"));
        let escaped = say(&conn, "s", "\0json:\"\\u0000json:literal\"");
        let broken = say(&conn, "s", "\0json:{not json");
        let as_bytes = say(&conn, "s", "placeholder");
        set_blob(
            &conn,
            as_bytes,
            "content",
            format!("\0json:{parts}").as_bytes(),
        );
        let plain = say(&conn, "s", "json: no marker");

        let events: Vec<Value> = drain(&HermesAgent::new(), &path, "s").concat();
        assert_eq!(ids(&events), [structured, escaped, broken, as_bytes, plain]);
        let decoded: Value = serde_json::from_str(parts).unwrap();
        assert_eq!(events[0]["content"], decoded);
        assert_eq!(events[1]["content"], "\0json:literal");
        assert_eq!(events[2]["content"], "\0json:{not json");
        assert_eq!(events[3]["content"], decoded);
        assert_eq!(events[4]["content"], "json: no marker");
    }

    #[test]
    fn test_read_incremental_keeps_unparsable_tool_calls_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = create_store(dir.path(), 33);
        add_message(
            &conn,
            "s",
            "assistant",
            None,
            Some("not json"),
            None,
            None,
            1.0,
        );
        say(&conn, "s", "after");

        let batches = drain(&HermesAgent::new(), &path, "s");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 2);
        assert_eq!(batches[0][0]["tool_calls"], "not json");
    }

    #[test]
    fn test_read_incremental_accepts_later_schema_versions() {
        for version in [32, 33, 40] {
            let dir = tempfile::tempdir().unwrap();
            let (path, conn) = create_store(dir.path(), version);
            let expected = [say(&conn, "s", "one"), say(&conn, "s", "two")];

            let batches = drain(&HermesAgent::new(), &path, "s");
            let read: Vec<i64> = batches.iter().flat_map(|batch| ids(batch)).collect();
            assert_eq!(read, expected, "schema version {version}");
        }
    }

    #[test]
    fn test_read_incremental_refuses_unsupported_store() {
        // (what is wrong with the store, SQL that makes it so, text the error names)
        let cases = [
            (
                "version below the minimum",
                "UPDATE schema_version SET version = 31",
                "schema version 31",
            ),
            (
                "no schema_version table",
                "DROP TABLE schema_version",
                "schema_version",
            ),
            (
                "empty schema_version table",
                "DELETE FROM schema_version",
                "holds no version",
            ),
            (
                "messages without tool_calls",
                "ALTER TABLE messages DROP COLUMN tool_calls",
                "tool_calls",
            ),
            (
                "messages without tool_name, which only the column probe selects",
                "ALTER TABLE messages DROP COLUMN tool_name",
                "tool_name",
            ),
            (
                "later version without message_uid",
                "UPDATE schema_version SET version = 40; \
                 ALTER TABLE messages DROP COLUMN message_uid",
                "message_uid",
            ),
        ];
        for (what, sql, names) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (path, conn) = create_store(dir.path(), 33);
            say(&conn, "s", "a row that must not be read");
            conn.execute_batch(sql).unwrap();
            drop(conn);

            // The session with a row, and one with none: the store is refused
            // before any row is looked for.
            for session in ["s", "unseen"] {
                let message = unsupported_reason(&path, session);
                assert!(message.contains(names), "{what}, {session}: {message}");
            }
        }
    }

    #[test]
    fn test_read_incremental_bounds_batch_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = create_store(dir.path(), 33);
        let huge = "x".repeat(6 * 1024 * 1024);
        let expected = [
            say(&conn, "s", "small one"),
            say(&conn, "s", "small two"),
            say(&conn, "s", &huge),
            say(&conn, "s", "small three"),
            say(&conn, "s", "small four"),
        ];

        let batches = drain(&HermesAgent::new(), &path, "s");
        let read: Vec<i64> = batches.iter().flat_map(|batch| ids(batch)).collect();
        assert_eq!(read, expected);
        assert_eq!(batches.len(), 3);
        for batch in &batches {
            let bytes: usize = batch
                .iter()
                .map(|event| event["content"].as_str().map_or(0, str::len))
                .sum();
            assert!(
                batch.len() == 1 || bytes as u64 <= BATCH_SOURCE_BYTES,
                "batch of {} rows holds {bytes} bytes",
                batch.len()
            );
        }
    }

    #[test]
    fn test_extract_event_ids_and_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = create_store(dir.path(), 33);
        let calls = r#"[{"id":"call_a"},{"id":"call_b"}]"#;
        add_message(
            &conn,
            "s",
            "assistant",
            None,
            Some(calls),
            None,
            Some("uid-1"),
            1700000123.9,
        );
        add_message(
            &conn,
            "s",
            "tool",
            Some("ok"),
            None,
            Some("call_a"),
            None,
            5.0,
        );
        let agent = HermesAgent::new();
        let events: Vec<Value> = drain(&agent, &path, "s").concat();
        let meta = std::fs::metadata(&path).unwrap();

        // message_uid wins over the row id; with no tool_call_id, the first call's id.
        assert_eq!(
            agent.extract_event_ids(&events[0]),
            (Some("uid-1".to_string()), None, Some("call_a".to_string()))
        );
        // No message_uid: the row id. The tool_call_id is the tool use id.
        assert_eq!(
            agent.extract_event_ids(&events[1]),
            (
                Some(events[1]["id"].as_i64().unwrap().to_string()),
                None,
                Some("call_a".to_string())
            )
        );
        assert_eq!(
            agent.extract_event_timestamp(&events[0], &meta, true),
            1700000123
        );
    }
}
