//! Task13c W22: xAI Grok's agent host fires Claude-compatible hooks, so its
//! edits reach the Claude preset. The transcript's observed origin decides the
//! agent: a transcript under the Grok home is `grok`, never `claude`.

use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use crate::transcript_catch_up::{
    append, assert_fully_read_for, drain, repo_without_sweep, session_events,
};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const SESSION_ID: &str = "task13c-origin-session";

/// A Claude-shaped transcript: Grok's has `role` + `message.content` only.
fn write_transcript(path: &Path, model: Option<&str>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut message = json!({"role": "assistant", "content": [{"type": "text", "text": "ok"}]});
    if let Some(model) = model {
        message["model"] = json!(model);
    }
    let lines = [
        json!({"role": "user", "message": {"content": "write the file"}}),
        json!({"type": "assistant", "role": "assistant", "message": message}),
    ];
    fs::write(
        path,
        lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
    )
    .unwrap();
}

fn claude_hook_edit(repo: &TestRepo, transcript: &Path, envs: &[(&str, &str)]) {
    let file_path = repo.path().join("origin.txt");
    for event in ["PreToolUse", "PostToolUse"] {
        if event == "PostToolUse" {
            fs::write(&file_path, "alpha\nbeta\n").unwrap();
        }
        let input = json!({
            "session_id": SESSION_ID,
            "cwd": repo.canonical_path().to_string_lossy().to_string(),
            "hook_event_name": event,
            "tool_name": "Write",
            "tool_use_id": "write-1",
            "tool_input": {"file_path": file_path.to_string_lossy().to_string()},
            "transcript_path": transcript.to_string_lossy().to_string(),
        })
        .to_string();
        repo.git_ai_with_env(&["checkpoint", "claude", "--hook-input", &input], envs)
            .unwrap_or_else(|e| panic!("{event} checkpoint failed: {e}"));
    }
}

fn commit_and_agent(repo: &TestRepo) -> (String, String) {
    let commit = repo.stage_all_and_commit("Agent edit").unwrap();
    repo.filename("origin.txt")
        .assert_committed_lines(crate::lines!["alpha".ai(), "beta".ai()]);
    let sessions = &commit.authorship_log.metadata.sessions;
    assert_eq!(sessions.len(), 1, "expected exactly one session");
    let agent = &sessions.values().next().unwrap().agent_id;
    (agent.tool.clone(), agent.model.clone())
}

fn grok_transcript(repo: &TestRepo) -> PathBuf {
    repo.test_home_path()
        .join(".grok/agent-host/projects/Users-test-lab/agent-transcripts")
        .join(SESSION_ID)
        .join(format!("{SESSION_ID}.jsonl"))
}

#[test]
fn test_grok_transcript_without_model_is_grok_unknown() {
    let repo = TestRepo::new();
    let transcript = grok_transcript(&repo);
    write_transcript(&transcript, None);
    claude_hook_edit(&repo, &transcript, &[]);
    assert_eq!(
        commit_and_agent(&repo),
        ("grok".to_string(), "unknown".to_string())
    );
}

#[test]
fn test_grok_transcript_model_is_used() {
    let repo = TestRepo::new();
    let transcript = grok_transcript(&repo);
    write_transcript(&transcript, Some("grok-test-model"));
    claude_hook_edit(&repo, &transcript, &[]);
    assert_eq!(
        commit_and_agent(&repo),
        ("grok".to_string(), "grok-test-model".to_string())
    );
}

// --- Grok's own per-conversation files (W47) -----------------------------------

/// `~/.grok/agent-host/sessions/<conversation>/<name>`.
fn write_session_file(repo: &TestRepo, name: &str, content: &str) {
    let dir = repo
        .test_home_path()
        .join(".grok/agent-host/sessions")
        .join(SESSION_ID);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), content).unwrap();
}

fn turn(number: u64, model: &str) -> Value {
    let tokens = json!({
        "inputTokens": 100 * number, "outputTokens": 10, "cachedReadTokens": 50,
        "cacheCreationTokens": 0, "reasoningTokens": 4, "totalTokens": 110, "modelCalls": 2,
    });
    let mut turn = tokens.clone();
    turn["turnNumber"] = json!(number);
    turn["turnId"] = json!(format!("turn-{number}"));
    turn["endedAt"] = json!("2026-12-03T08:40:28.000Z");
    turn["modelUsage"] = json!({model: tokens});
    turn
}

fn usage(conversation: &str, turns: &[Value]) -> String {
    let models: serde_json::Map<String, Value> = turns
        .iter()
        .flat_map(|turn| turn["modelUsage"].as_object().unwrap().clone())
        .collect();
    json!({
        "sessionId": conversation,
        "session": {"inputTokens": 999_999, "modelUsage": models},
        "turns": turns,
    })
    .to_string()
}

#[test]
fn test_grok_model_is_the_used_one_else_the_selected_one() {
    let used = usage(SESSION_ID, &[turn(1, "grok-used")]);
    let two_models = usage(SESSION_ID, &[turn(1, "grok-a"), turn(2, "grok-b")]);
    let cases = [
        (Some(used.as_str()), Some("grok-selected\n"), "grok-used"),
        (None, Some("grok-selected\n"), "grok-selected"),
        (Some(&two_models), Some("grok-selected"), "grok-selected"),
        (
            Some(&used[..used.len() / 2]),
            Some("grok-selected"),
            "grok-selected",
        ),
        (
            Some(&usage("another-conversation", &[turn(1, "grok-other")])),
            None,
            "unknown",
        ),
        (None, Some("auto"), "unknown"),
        (None, Some(&"x".repeat(10_000)), "unknown"),
    ];
    for (usage, selected, expected) in cases {
        let repo = TestRepo::new();
        let transcript = grok_transcript(&repo);
        write_transcript(&transcript, None);
        if let Some(usage) = usage {
            write_session_file(&repo, "usage.json", usage);
        }
        if let Some(selected) = selected {
            write_session_file(&repo, "grok-session-model", selected);
        }
        claude_hook_edit(&repo, &transcript, &[]);
        assert_eq!(
            commit_and_agent(&repo),
            ("grok".to_string(), expected.to_string())
        );
    }
}

fn stop(repo: &TestRepo, transcript: &Path) {
    let input = json!({
        "session_id": SESSION_ID, "hook_event_name": "Stop",
        "cwd": repo.canonical_path(), "transcript_path": transcript,
    });
    repo.git_ai(&["checkpoint", "claude", "--hook-input", &input.to_string()])
        .unwrap();
    drain(repo);
}

fn grok_turns(repo: &TestRepo) -> Vec<(Option<String>, Value)> {
    let mut events = session_events(repo);
    events.retain(|(_, event)| event["type"] == "grok.turn_usage");
    events
}

#[test]
fn test_grok_transcript_is_read_once_as_grok() {
    let repo = repo_without_sweep();
    let transcript = grok_transcript(&repo);
    // Grok may write its transcript after the first edit hooks.
    claude_hook_edit(&repo, &transcript, &[]);
    write_transcript(&transcript, None);
    stop(&repo, &transcript);
    assert_fully_read_for(&repo, "grok", &transcript, 2);

    append(&transcript, &["{\"role\":\"assistant\"}\n".to_string()]);
    stop(&repo, &transcript);
    stop(&repo, &transcript);
    assert_fully_read_for(&repo, "grok", &transcript, 3);
    let ids: Vec<_> = session_events(&repo)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(
        ids,
        ["line:1", "line:2", "line:3"].map(|id| Some(id.to_string()))
    );
}

#[test]
fn test_each_finished_grok_turn_is_recorded_once() {
    let repo = repo_without_sweep();
    let transcript = grok_transcript(&repo);
    write_transcript(&transcript, None);
    claude_hook_edit(&repo, &transcript, &[]);
    drain(&repo);
    assert_eq!(grok_turns(&repo), []);

    // Written after the edit hooks, near the end of the turn.
    write_session_file(
        &repo,
        "usage.json",
        &usage(SESSION_ID, &[turn(1, "grok-4.7")]),
    );
    stop(&repo, &transcript);
    stop(&repo, &transcript);
    let first = json!({
        "type": "grok.turn_usage", "turn_id": "turn-1", "model": "grok-4.7",
        "ended_at": 1_796_287_228,
        "input_tokens": 100, "output_tokens": 10, "cache_read_tokens": 50,
        "cache_write_tokens": 0, "reasoning_tokens": 4,
    });
    assert_eq!(grok_turns(&repo), [(Some("turn-1".to_string()), first)]);

    // Half-written, then complete: turn 2 arrives once, at the next commit.
    let both = usage(SESSION_ID, &[turn(1, "grok-4.7"), turn(2, "grok-4.7")]);
    write_session_file(&repo, "usage.json", &both[..both.len() / 2]);
    stop(&repo, &transcript);
    write_session_file(&repo, "usage.json", &both);
    repo.stage_all_and_commit("Agent edit").unwrap();
    repo.filename("origin.txt")
        .assert_committed_lines(crate::lines!["alpha".ai(), "beta".ai()]);
    drain(&repo);
    let ids: Vec<_> = grok_turns(&repo).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, ["turn-1", "turn-2"].map(|id| Some(id.to_string())));
}

#[test]
fn test_another_conversations_grok_usage_is_never_recorded() {
    let repo = repo_without_sweep();
    let transcript = grok_transcript(&repo);
    write_transcript(&transcript, None);
    let other = usage("another-conversation", &[turn(1, "grok-4.7")]);
    write_session_file(&repo, "usage.json", &other);
    claude_hook_edit(&repo, &transcript, &[]);
    stop(&repo, &transcript);
    assert_eq!(grok_turns(&repo), []);
}

#[test]
fn test_claude_transcript_is_unchanged() {
    let repo = TestRepo::new();
    let transcript = repo
        .test_home_path()
        .join(".claude/projects/Users-test-lab")
        .join(format!("{SESSION_ID}.jsonl"));
    write_transcript(&transcript, Some("claude-haiku-5-5"));
    claude_hook_edit(&repo, &transcript, &[]);
    assert_eq!(
        commit_and_agent(&repo),
        ("claude".to_string(), "claude-haiku-5-5".to_string())
    );
}

#[test]
fn test_claude_config_dir_transcript_is_unchanged() {
    let repo = TestRepo::new();
    let config_dir = repo.test_home_path().join("custom-claude-config");
    let transcript = config_dir
        .join("projects/Users-test-lab")
        .join(format!("{SESSION_ID}.jsonl"));
    write_transcript(&transcript, Some("claude-haiku-5-5"));
    claude_hook_edit(
        &repo,
        &transcript,
        &[("CLAUDE_CONFIG_DIR", &config_dir.to_string_lossy())],
    );
    assert_eq!(
        commit_and_agent(&repo),
        ("claude".to_string(), "claude-haiku-5-5".to_string())
    );
}

crate::reuse_tests_in_worktree!(
    test_grok_transcript_without_model_is_grok_unknown,
    test_grok_transcript_model_is_used,
    test_claude_transcript_is_unchanged,
    test_claude_config_dir_transcript_is_unchanged,
);
