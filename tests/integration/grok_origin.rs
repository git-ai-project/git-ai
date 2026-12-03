//! Task13c W22: xAI Grok's agent host fires Claude-compatible hooks, so its
//! edits reach the Claude preset. The transcript's observed origin decides the
//! agent: a transcript under the Grok home is `grok`, never `claude`.

use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use serde_json::json;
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
