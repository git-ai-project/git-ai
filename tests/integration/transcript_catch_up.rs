//! Task13c W21: a Claude transcript keeps growing after the last edit hook (tool
//! result, final reply, usage). Those lines must still be read, exactly once,
//! even with the periodic/commit sweep disabled: on the Claude `Stop` hook, and
//! as a backstop when the repo commits.

use crate::repos::test_repo::{TEST_HOME_METRICS_DB, TestRepo};
use git_ai::metrics::db::MetricsDatabase;
use git_ai::metrics::types::MetricEventId;
use git_ai::streams::{StreamRecord, StreamsDatabase};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const SESSION_ID: &str = "task13c-w21-session";

fn transcript_line(kind: &str, n: usize) -> String {
    let message = if kind == "user" {
        json!({"role": "user", "content": format!("turn {n}")})
    } else {
        json!({"role": "assistant", "model": "claude-haiku-5-5", "id": format!("msg{n}"),
               "content": [{"type": "text", "text": format!("reply {n}")}],
               "usage": {"input_tokens": 1, "output_tokens": 1}})
    };
    format!(
        "{}\n",
        json!({"type": kind, "message": message, "uuid": format!("{kind}-{n}"),
               "sessionId": SESSION_ID, "timestamp": format!("2026-12-02T00:00:{n:02}Z")})
    )
}

pub(crate) fn append(path: &Path, lines: &[String]) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    for line in lines {
        file.write_all(line.as_bytes()).unwrap();
    }
}

fn claude_hook(repo: &TestRepo, transcript: &Path, fields: serde_json::Value) {
    let mut input = json!({
        "session_id": SESSION_ID,
        "cwd": repo.canonical_path().to_string_lossy().to_string(),
        "transcript_path": transcript.to_string_lossy().to_string(),
    });
    for (key, value) in fields.as_object().unwrap() {
        input[key] = value.clone();
    }
    repo.git_ai(&["checkpoint", "claude", "--hook-input", &input.to_string()])
        .unwrap_or_else(|e| panic!("claude hook failed: {e}"));
}

/// A Claude session whose transcript has 2 lines when the edit hooks fire.
fn session_with_one_edit(repo: &TestRepo) -> PathBuf {
    let transcript = repo
        .test_home_path()
        .join(".claude/projects/Users-test-lab")
        .join(format!("{SESSION_ID}.jsonl"));
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    append(
        &transcript,
        &[transcript_line("user", 1), transcript_line("assistant", 2)],
    );
    let file_path = repo.path().join("w21.txt");
    for event in ["PreToolUse", "PostToolUse"] {
        if event == "PostToolUse" {
            fs::write(&file_path, "alpha\n").unwrap();
        }
        claude_hook(
            repo,
            &transcript,
            json!({"hook_event_name": event, "tool_name": "Write", "tool_use_id": "write-1",
                   "tool_input": {"file_path": file_path.to_string_lossy().to_string()}}),
        );
    }
    drain(repo);
    transcript
}

/// The rest of the turn, written after the last edit hook.
fn grow_after_last_hook(transcript: &Path) {
    append(
        transcript,
        &[
            transcript_line("user", 3),
            transcript_line("assistant", 4),
            transcript_line("assistant", 5),
        ],
    );
}

pub(crate) fn drain(repo: &TestRepo) {
    repo.sync_daemon();
    repo.git_ai(&["await", "--timeout", "60"])
        .expect("await should drain the transcript worker");
}

fn internal_db(repo: &TestRepo, name: &str) -> PathBuf {
    repo.daemon_home_path()
        .join(".git-ai")
        .join("internal")
        .join(name)
}

fn tracked_stream(repo: &TestRepo, tool: &str) -> StreamRecord {
    let db = StreamsDatabase::open(internal_db(repo, "transcripts-db")).unwrap();
    let rows: Vec<StreamRecord> = db
        .all_streams()
        .unwrap()
        .into_iter()
        .filter(|row| row.tool == tool && row.stream_kind == "transcript")
        .collect();
    assert_eq!(rows.len(), 1, "one tracked {tool} transcript");
    rows.into_iter().next().unwrap()
}

/// Each recorded kind-5 event: its ID and its raw line, oldest first.
pub(crate) fn session_events(repo: &TestRepo) -> Vec<(Option<String>, Value)> {
    MetricsDatabase::open_at_path(&internal_db(repo, "metrics-db"))
        .unwrap()
        .get_metric_history(0, None, &[MetricEventId::SessionEvent as u16])
        .unwrap()
        .into_iter()
        .map(|record| {
            let values = record.event.values;
            let id = values.get("1").and_then(Value::as_str).map(str::to_string);
            (id, values["0"].clone())
        })
        .collect()
}

fn transcript_event_count(repo: &TestRepo) -> i64 {
    let metrics = git_ai::sqlite::open_with_memory_limits(internal_db(repo, "metrics-db")).unwrap();
    metrics
        .query_row(
            "SELECT COUNT(*) FROM metrics WHERE event_kind = 5",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

fn assert_fully_read(repo: &TestRepo, transcript: &Path, expected_events: i64) {
    assert_fully_read_for(repo, "claude", transcript, expected_events);
}

pub(crate) fn assert_fully_read_for(
    repo: &TestRepo,
    tool: &str,
    transcript: &Path,
    expected_events: i64,
) {
    assert_eq!(
        tracked_stream(repo, tool).watermark_value,
        fs::metadata(transcript).unwrap().len().to_string(),
        "watermark must reach the end of the transcript"
    );
    assert_eq!(transcript_event_count(repo), expected_events);
}

pub(crate) fn repo_without_sweep() -> TestRepo {
    TestRepo::new_with_daemon_env(&[("GIT_AI_TRANSCRIPT_SWEEP", "false"), TEST_HOME_METRICS_DB])
}

#[test]
fn test_claude_stop_hook_reads_transcript_lines_after_last_edit() {
    let repo = repo_without_sweep();
    let transcript = session_with_one_edit(&repo);
    assert_fully_read(&repo, &transcript, 2);

    grow_after_last_hook(&transcript);
    claude_hook(
        &repo,
        &transcript,
        json!({"hook_event_name": "Stop", "stop_hook_active": false}),
    );
    drain(&repo);
    assert_fully_read(&repo, &transcript, 5);

    // A second Stop with nothing new reads nothing twice.
    claude_hook(
        &repo,
        &transcript,
        json!({"hook_event_name": "Stop", "stop_hook_active": false}),
    );
    drain(&repo);
    assert_fully_read(&repo, &transcript, 5);
}

#[test]
fn test_commit_reads_transcript_lines_after_last_edit() {
    let repo = repo_without_sweep();
    let transcript = session_with_one_edit(&repo);
    assert_fully_read(&repo, &transcript, 2);

    grow_after_last_hook(&transcript);
    repo.stage_all_and_commit("Commit after the agent turn")
        .unwrap();
    drain(&repo);
    assert_fully_read(&repo, &transcript, 5);

    // A later commit with nothing new reads nothing twice.
    fs::write(repo.path().join("later.txt"), "later\n").unwrap();
    repo.stage_all_and_commit("Later commit").unwrap();
    drain(&repo);
    assert_fully_read(&repo, &transcript, 5);
}

/// W24: Cursor reads its transcript only on edit hooks, when it holds just the
/// prompt; the reply and tool calls are written later. The commit catch-up
/// covers it the same way.
#[test]
fn test_commit_reads_cursor_transcript_lines_after_last_edit() {
    let repo = repo_without_sweep();
    let transcript = repo
        .test_home_path()
        .join(".cursor/projects/Users-test-lab/agent-transcripts/conv-w24/conv-w24.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let line = |role: &str, text: &str| {
        format!(
            "{}\n",
            json!({"role": role, "message": {"content": [{"type": "text", "text": text}]}})
        )
    };
    append(&transcript, &[line("user", "write the file")]);

    let file_path = repo.path().join("w24.txt");
    for event in ["preToolUse", "postToolUse"] {
        if event == "postToolUse" {
            fs::write(&file_path, "alpha\n").unwrap();
        }
        let input = json!({
            "conversation_id": "conv-w24",
            "workspace_roots": [repo.canonical_path().to_string_lossy().to_string()],
            "hook_event_name": event,
            "tool_name": "Write",
            "model": "default",
            "transcript_path": transcript.to_string_lossy().to_string(),
            "tool_input": {"file_path": file_path.to_string_lossy().to_string()},
        })
        .to_string();
        repo.git_ai(&["checkpoint", "cursor", "--hook-input", &input])
            .unwrap_or_else(|e| panic!("cursor {event} failed: {e}"));
    }
    drain(&repo);
    assert_fully_read_for(&repo, "cursor", &transcript, 1);

    append(
        &transcript,
        &[
            line("assistant", "created the file"),
            line("assistant", "done"),
        ],
    );
    repo.stage_all_and_commit("Commit after the Cursor turn")
        .unwrap();
    drain(&repo);
    assert_fully_read_for(&repo, "cursor", &transcript, 3);
}
