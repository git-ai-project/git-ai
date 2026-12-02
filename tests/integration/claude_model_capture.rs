//! Task13b: a Claude Code model recorded in the transcript must reach the note,
//! even when large non-message entries push it out of a small tail window, and
//! even when an earlier hook in the same session could not yet read it.

use crate::repos::test_repo::TestRepo;
use serde_json::json;
use std::fs;
use std::io::Write;
use std::path::Path;

const SESSION_ID: &str = "task13b-haiku-session";

fn header_lines(count: usize) -> String {
    // Claude Code writes several entries without a model before the first reply.
    (0..count)
        .map(|i| {
            format!(
                "{}\n",
                json!({"type": "queue-operation", "operation": "enqueue", "seq": i})
            )
        })
        .collect()
}

fn assistant_line(model: &str, tool_name: &str) -> String {
    format!(
        "{}\n",
        json!({
            "type": "assistant",
            "sessionId": SESSION_ID,
            "message": {
                "role": "assistant",
                "model": model,
                "content": [{"type": "tool_use", "id": "toolu_1", "name": tool_name, "input": {}}]
            }
        })
    )
}

fn tool_result_line() -> String {
    format!(
        "{}\n",
        json!({
            "type": "user",
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}]}
        })
    )
}

fn attachment_line(bytes: usize) -> String {
    format!(
        "{}\n",
        json!({"type": "attachment", "attachment": {"content": "x".repeat(bytes)}})
    )
}

fn append(path: &Path, text: &str) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

fn hook(
    repo: &TestRepo,
    transcript: &Path,
    event: &str,
    tool: &str,
    tool_input: serde_json::Value,
) {
    let input = json!({
        "session_id": SESSION_ID,
        "cwd": repo.canonical_path().to_string_lossy().to_string(),
        "hook_event_name": event,
        "tool_name": tool,
        "tool_use_id": format!("{tool}-1"),
        "tool_input": tool_input,
        "transcript_path": transcript.to_string_lossy().to_string(),
    })
    .to_string();
    repo.git_ai_with_stdin(
        &["checkpoint", "claude", "--hook-input", "stdin"],
        input.as_bytes(),
    )
    .unwrap_or_else(|e| panic!("{event} {tool} checkpoint failed: {e}"));
}

fn model_keys(repo: &TestRepo) -> Vec<(String, u32)> {
    repo.stats()
        .expect("stats should succeed")
        .tool_model_breakdown
        .into_iter()
        .map(|(key, stats)| (key, stats.ai_additions))
        .collect()
}

const SIX_LINES: &str = "one\ntwo\nthree\nfour\nfive\nsix\n";

/// Task13 gate A1 shape: the model line is followed by a >51,200-byte attachment
/// before the Bash hook fires. On `main` the tail window misses the model and the
/// head window (20 lines) is too short, so the session became `claude::unknown`.
#[test]
fn claude_model_survives_large_attachment_after_model_line() {
    let repo = TestRepo::new();
    let root = repo.canonical_path();
    fs::write(root.join("README.md"), "lab\n").unwrap();
    repo.stage_all_and_commit("initial").unwrap();

    let transcript_dir = tempfile::tempdir().unwrap();
    let transcript = transcript_dir.path().join(format!("{SESSION_ID}.jsonl"));
    append(&transcript, &header_lines(25));
    append(&transcript, &assistant_line("claude-haiku-5-5", "Bash"));
    append(&transcript, &tool_result_line());
    append(&transcript, &attachment_line(60_000));

    let ls = json!({"command": "ls"});
    hook(&repo, &transcript, "PreToolUse", "Bash", ls.clone());
    hook(&repo, &transcript, "PostToolUse", "Bash", ls);

    let file_path = root.join("notes.txt");
    let write_input = json!({"file_path": file_path.to_string_lossy(), "content": SIX_LINES});
    hook(
        &repo,
        &transcript,
        "PreToolUse",
        "Write",
        write_input.clone(),
    );
    fs::write(&file_path, SIX_LINES).unwrap();
    append(&transcript, &attachment_line(60_000));
    hook(&repo, &transcript, "PostToolUse", "Write", write_input);

    let commit = repo.stage_all_and_commit("add notes").unwrap();
    let models: Vec<_> = commit
        .authorship_log
        .metadata
        .sessions
        .values()
        .map(|record| record.agent_id.model.clone())
        .collect();
    assert_eq!(models, vec!["claude-haiku-5-5".to_string()]);
    assert_eq!(
        model_keys(&repo),
        vec![("claude::claude-haiku-5-5".to_string(), 6)]
    );
}

/// Part B through the real hook path: a Bash command writes lines before any
/// model is in the transcript (an `unknown` checkpoint that owns lines), then
/// the Write hook of the same session reads Haiku. The note keeps one session
/// record, with the known model, and both files' lines move to it.
#[test]
fn claude_unknown_session_record_takes_later_known_model() {
    let repo = TestRepo::new();
    let root = repo.canonical_path();
    fs::write(root.join("README.md"), "lab\n").unwrap();
    repo.stage_all_and_commit("initial").unwrap();

    let transcript_dir = tempfile::tempdir().unwrap();
    let transcript = transcript_dir.path().join(format!("{SESSION_ID}.jsonl"));
    append(&transcript, &header_lines(5));

    let early = json!({"command": "printf 'a\\nb\\nc\\n' > early.txt"});
    hook(&repo, &transcript, "PreToolUse", "Bash", early.clone());
    fs::write(root.join("early.txt"), "a\nb\nc\n").unwrap();
    hook(&repo, &transcript, "PostToolUse", "Bash", early);

    append(&transcript, &assistant_line("claude-haiku-5-5", "Write"));
    let file_path = root.join("notes.txt");
    let write_input = json!({"file_path": file_path.to_string_lossy(), "content": SIX_LINES});
    hook(
        &repo,
        &transcript,
        "PreToolUse",
        "Write",
        write_input.clone(),
    );
    fs::write(&file_path, SIX_LINES).unwrap();
    hook(&repo, &transcript, "PostToolUse", "Write", write_input);

    let commit = repo.stage_all_and_commit("add notes").unwrap();
    let models: Vec<_> = commit
        .authorship_log
        .metadata
        .sessions
        .values()
        .map(|record| record.agent_id.model.clone())
        .collect();
    assert_eq!(models, vec!["claude-haiku-5-5".to_string()]);
    assert_eq!(
        model_keys(&repo),
        vec![("claude::claude-haiku-5-5".to_string(), 9)]
    );
}
