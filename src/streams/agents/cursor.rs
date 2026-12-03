//! Cursor agent implementation with sweep discovery.

use crate::authorship::authorship_log_serialization::generate_session_id;
use crate::streams::agent::{Agent, PathResolverKind, StreamDescriptor};
use crate::streams::model_extraction::observed_model;
use crate::streams::sweep::{DiscoveredSession, StreamFormat, SweepStrategy};
use crate::streams::types::{StreamBatch, StreamError};
use crate::streams::watermark::{ByteOffsetWatermark, WatermarkStrategy};
use rusqlite::OpenFlags;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where Cursor keeps the transcript of one reported conversation and workspace.
///
/// The ID becomes a file name, so an ID that isn't a plain name gives `None`.
pub fn transcript_path(home: &Path, workspace: &str, conversation_id: &str) -> Option<PathBuf> {
    let is_plain_name = !conversation_id.is_empty()
        && conversation_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    let project = workspace
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    (is_plain_name && !project.is_empty()).then(|| {
        home.join(".cursor/projects")
            .join(project)
            .join("agent-transcripts")
            .join(conversation_id)
            .join(format!("{conversation_id}.jsonl"))
    })
}

/// `path` if it exists, else the same file under the root of Cursor's newer agent
/// host. Only these two fixed places are checked; no folder is scanned.
pub fn existing_transcript(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    let cursor_root = path
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == ".cursor"))?;
    let hosted = cursor_root
        .parent()?
        .join(".grok/agent-host-daemon")
        .join(path.strip_prefix(cursor_root).ok()?);
    hosted.is_file().then_some(hosted)
}

/// Rows older than this are not read: the table has no index on the conversation.
const TRACKED_MODEL_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// Cursor writes an edit's row about 0.1 s after the file, often while the
/// `postToolUse` hook is already running.
const TRACKED_ROW_WAIT: Duration = Duration::from_secs(1);
const TRACKED_ROW_POLL: Duration = Duration::from_millis(25);

/// The model that Cursor's own tracking database names for an edit of `files` in
/// this conversation, or `None` when it names no real model for the conversation.
///
/// Best evidence first (founder decision, 2026-12-03: a value over `unknown`):
/// 1. the row for this edit: one of `files`, written since that file last changed.
///    Cursor writes it late, so this waits for it briefly;
/// 2. otherwise the newest real model in the same conversation. After a model switch
///    that can be the previous model, if this edit's own row never arrives.
///
/// Reads no file content, read-only. `immutable` means no lock, so Cursor is never
/// held up; a rollback journal next to the file means Cursor is writing, and then the
/// file isn't trusted. The database is private to Cursor: a schema that doesn't match
/// is an error, and every error is `None`.
pub fn tracked_model(home: &Path, conversation_id: &str, files: &[PathBuf]) -> Option<String> {
    let db_path = home.join(".cursor/ai-tracking/ai-code-tracking.db");
    let journal = db_path.with_extension("db-journal");
    if !db_path.is_file() {
        return None;
    }
    let deadline = Instant::now() + TRACKED_ROW_WAIT;
    let mut newest_in_conversation = None;
    loop {
        if !journal.exists() {
            let rows = query_tracked_rows(&db_path, conversation_id);
            if !journal.exists() {
                let rows = rows.ok()?;
                let is_this_edit = |row: &&TrackedRow| {
                    files.iter().any(|file| {
                        row.file.as_deref() == Some(&*file.to_string_lossy())
                            && changed_at_millis(file).is_some_and(|at| row.created_at >= at)
                    })
                };
                let this_edit = rows.iter().filter(is_this_edit).collect::<Vec<_>>();
                newest_in_conversation = rows.iter().find_map(TrackedRow::real_model);
                if !this_edit.is_empty() {
                    return this_edit
                        .into_iter()
                        .find_map(TrackedRow::real_model)
                        .or(newest_in_conversation);
                }
            }
        }
        if Instant::now() >= deadline {
            return newest_in_conversation;
        }
        std::thread::sleep(TRACKED_ROW_POLL);
    }
}

struct TrackedRow {
    file: Option<String>,
    model: Option<String>,
    created_at: i64,
}

impl TrackedRow {
    fn real_model(&self) -> Option<String> {
        observed_model(self.model.as_deref()?).map(str::to_string)
    }
}

fn changed_at_millis(file: &Path) -> Option<i64> {
    let changed_at = fs::metadata(file).ok()?.modified().ok()?;
    Some(chrono::DateTime::<chrono::Utc>::from(changed_at).timestamp_millis())
}

/// The conversation's files and models, newest first.
fn query_tracked_rows(db_path: &Path, conversation_id: &str) -> rusqlite::Result<Vec<TrackedRow>> {
    let mut uri = url::Url::from_file_path(db_path)
        .map_err(|_| rusqlite::Error::InvalidPath(db_path.to_path_buf()))?;
    uri.set_query(Some("mode=ro&immutable=1"));
    let db = crate::sqlite::open_with_flags_and_memory_limits(
        uri.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    let since = (chrono::Utc::now() - TRACKED_MODEL_WINDOW).timestamp_millis();
    db.prepare(
        "SELECT fileName, model, MAX(createdAt) FROM ai_code_hashes \
         WHERE createdAt >= ?1 AND conversationId = ?2 GROUP BY fileName, model \
         ORDER BY MAX(createdAt) DESC, MAX(rowid) DESC",
    )?
    .query_map((since, conversation_id), |row| {
        Ok(TrackedRow {
            file: row.get(0)?,
            model: row.get(1)?,
            created_at: row.get(2)?,
        })
    })?
    .collect()
}

/// Cursor agent that discovers conversations from Cursor storage.
pub struct CursorAgent {
    batch_size: usize,
}

impl CursorAgent {
    pub fn new() -> Self {
        Self { batch_size: 1000 }
    }

    #[cfg(test)]
    pub fn with_batch_size(batch_size: usize) -> Self {
        Self { batch_size }
    }

    /// Scan for Cursor conversation files in standard locations.
    fn scan_conversation_files() -> Vec<PathBuf> {
        let mut paths = Vec::new();

        let base_dir = if let Ok(config_dir) = std::env::var("CURSOR_CONFIG_DIR") {
            Some(PathBuf::from(config_dir))
        } else {
            dirs::home_dir().map(|p| p.join(".cursor"))
        };

        let search_dirs = vec![base_dir.as_ref().map(|p| p.join("projects"))];

        for dir_opt in search_dirs {
            if let Some(dir) = dir_opt
                && dir.exists()
            {
                Self::scan_jsonl_recursive(&dir, &mut paths);
            }
        }

        paths
    }

    fn scan_jsonl_recursive(dir: &Path, paths: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                Self::scan_jsonl_recursive(&path, paths);
            } else if path.is_file() && path.extension().map(|ext| ext == "jsonl").unwrap_or(false)
            {
                paths.push(path);
            }
        }
    }
}

impl Default for CursorAgent {
    fn default() -> Self {
        Self::new()
    }
}

impl Agent for CursorAgent {
    fn batch_size_hint(&self) -> usize {
        self.batch_size
    }

    fn sweep_strategy(&self) -> SweepStrategy {
        // Poll every 30 minutes for new Cursor conversations
        SweepStrategy::Periodic(Duration::from_secs(30 * 60))
    }

    fn discover_sessions(&self) -> Result<Vec<DiscoveredSession>, StreamError> {
        let paths = Self::scan_conversation_files();
        let mut sessions = Vec::new();

        for path in paths {
            // Cursor conversation_id is the file stem
            let Some(external_session_id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
            else {
                continue;
            };
            let session_id = generate_session_id(&external_session_id, "cursor");

            let session = DiscoveredSession {
                session_id,
                tool: "cursor".to_string(),
                stream_path: path,
                external_session_id,
                external_parent_session_id: None,
            };

            sessions.push(session);
        }

        Ok(sessions)
    }

    fn read_incremental(
        &self,
        path: &Path,
        watermark: Box<dyn WatermarkStrategy>,
        session_id: &str,
    ) -> Result<StreamBatch, StreamError> {
        use std::fs::File;
        use std::io::{BufReader, Seek, SeekFrom};

        let byte_watermark = watermark
            .as_any()
            .downcast_ref::<ByteOffsetWatermark>()
            .ok_or_else(|| StreamError::Fatal {
                message: format!(
                    "Cursor reader requires ByteOffsetWatermark, got incompatible type for session {}",
                    session_id
                ),
            })?;

        let start_offset = byte_watermark.0;

        let file = File::open(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                StreamError::Fatal {
                    message: format!("Transcript file not found: {}", path.display()),
                }
            } else if e.kind() == std::io::ErrorKind::PermissionDenied {
                StreamError::Fatal {
                    message: format!("Permission denied reading transcript: {}", path.display()),
                }
            } else {
                StreamError::Transient {
                    message: format!("Failed to open transcript file: {}", e),
                    retry_after: std::time::Duration::from_secs(5),
                }
            }
        })?;

        let mut reader = BufReader::new(file);

        reader
            .seek(SeekFrom::Start(start_offset))
            .map_err(|e| StreamError::Transient {
                message: format!("Failed to seek to offset {}: {}", start_offset, e),
                retry_after: std::time::Duration::from_secs(5),
            })?;

        let batch_limit = self.batch_size_hint();
        let mut events = Vec::with_capacity(batch_limit);
        let mut current_offset = start_offset;
        let mut line_number = 0;

        let mut line = String::new();
        loop {
            match crate::streams::types::read_jsonl_line(&mut reader, &mut line).map_err(|e| {
                StreamError::Transient {
                    message: format!("I/O error reading line: {}", e),
                    retry_after: std::time::Duration::from_secs(5),
                }
            })? {
                crate::streams::types::JsonlLineState::Eof => break,
                crate::streams::types::JsonlLineState::Partial => break,
                crate::streams::types::JsonlLineState::Complete(bytes_read) => {
                    line_number += 1;
                    current_offset += bytes_read as u64;
                }
            }

            if line.trim().is_empty() {
                continue;
            }

            let entry: serde_json::Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(
                        line = line_number,
                        path = %path.display(),
                        error = %e,
                        "skipping malformed JSON line"
                    );
                    continue;
                }
            };

            events.push(entry);
            if events.len() >= batch_limit {
                break;
            }
        }

        let new_watermark = Box::new(ByteOffsetWatermark::new(current_offset));

        Ok(StreamBatch {
            events,
            new_watermark,
        })
    }

    fn extract_event_timestamp(
        &self,
        _event: &serde_json::Value,
        file_meta: &std::fs::Metadata,
        is_first_event: bool,
    ) -> u32 {
        crate::streams::agent::file_time_fallback(file_meta, is_first_event)
    }

    fn streams(&self) -> Vec<StreamDescriptor> {
        let format = StreamFormat::CursorJsonl;
        vec![StreamDescriptor {
            stream_kind: "transcript",
            format,
            watermark_type: format.watermark_type(),
            path_resolver: PathResolverKind::Custom(Box::new(existing_transcript)),
            shared: false,
            watermark_type_resolver: None,
            format_resolver: None,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sweep_strategy() {
        let agent = CursorAgent::new();
        assert_eq!(
            agent.sweep_strategy(),
            SweepStrategy::Periodic(Duration::from_secs(30 * 60))
        );
    }

    fn make_jsonl_line(i: usize) -> String {
        format!(
            r#"{{"role":"user","id":{},"message":{{"content":[{{"type":"text","text":"msg-{}"}}]}}}}"#,
            i, i
        )
    }

    fn drain_all(
        agent: &CursorAgent,
        path: &Path,
    ) -> (Vec<serde_json::Value>, Box<dyn WatermarkStrategy>) {
        let mut all = Vec::new();
        let mut wm: Box<dyn WatermarkStrategy> = Box::new(ByteOffsetWatermark::new(0));
        loop {
            let batch = agent.read_incremental(path, wm, "test").unwrap();
            if batch.events.is_empty() {
                wm = batch.new_watermark;
                break;
            }
            all.extend(batch.events);
            wm = batch.new_watermark;
        }
        (all, wm)
    }

    #[test]
    fn test_batch_resume_no_loss_or_repeat() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut file = NamedTempFile::new().unwrap();
        for i in 0..5 {
            writeln!(file, "{}", make_jsonl_line(i)).unwrap();
        }
        file.flush().unwrap();

        let agent = CursorAgent::with_batch_size(2);
        let (events, _) = drain_all(&agent, file.path());

        assert_eq!(events.len(), 5);
        let ids: Vec<u64> = events.iter().map(|e| e["id"].as_u64().unwrap()).collect();
        assert_eq!(ids, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn test_append_one_record_after_full_read() {
        use std::fs::OpenOptions;
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut file = NamedTempFile::new().unwrap();
        for i in 0..3 {
            writeln!(file, "{}", make_jsonl_line(i)).unwrap();
        }
        file.flush().unwrap();

        let agent = CursorAgent::with_batch_size(2);
        let (all, wm) = drain_all(&agent, file.path());
        assert_eq!(all.len(), 3);

        let mut f = OpenOptions::new().append(true).open(file.path()).unwrap();
        writeln!(f, "{}", make_jsonl_line(3)).unwrap();
        f.flush().unwrap();

        let batch = agent.read_incremental(file.path(), wm, "test").unwrap();
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.events[0]["id"].as_u64().unwrap(), 3);
    }

    #[test]
    fn test_append_several_records_after_full_read() {
        use std::fs::OpenOptions;
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut file = NamedTempFile::new().unwrap();
        for i in 0..3 {
            writeln!(file, "{}", make_jsonl_line(i)).unwrap();
        }
        file.flush().unwrap();

        let agent = CursorAgent::with_batch_size(2);
        let (_, mut wm) = drain_all(&agent, file.path());

        let mut f = OpenOptions::new().append(true).open(file.path()).unwrap();
        for i in 3..6 {
            writeln!(f, "{}", make_jsonl_line(i)).unwrap();
        }
        f.flush().unwrap();

        let mut new_events = Vec::new();
        loop {
            let batch = agent.read_incremental(file.path(), wm, "test").unwrap();
            wm = batch.new_watermark;
            if batch.events.is_empty() {
                break;
            }
            new_events.extend(batch.events);
        }
        assert_eq!(new_events.len(), 3);
        let ids: Vec<u64> = new_events
            .iter()
            .map(|e| e["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![3, 4, 5]);
    }

    #[test]
    fn test_read_incremental_basic() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"{{"role":"user","message":{{"content":[{{"type":"text","text":"Hello"}}]}}}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"role":"assistant","message":{{"content":[{{"type":"text","text":"Hi there"}}]}}}}"#
        )
        .unwrap();
        file.flush().unwrap();

        let agent = CursorAgent::new();
        let watermark = Box::new(ByteOffsetWatermark::new(0));
        let result = agent
            .read_incremental(file.path(), watermark, "test-session")
            .unwrap();

        assert_eq!(result.events.len(), 2);
        assert_eq!(result.events[0]["role"].as_str(), Some("user"));
        assert_eq!(result.events[1]["role"].as_str(), Some("assistant"));
    }
}
