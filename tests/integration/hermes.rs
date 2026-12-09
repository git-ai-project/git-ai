use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use serde_json::{Value, json};
use std::fs;

const SESSION_ID: &str = "hermes-session-1";
const MODEL: &str = "claude-opus-4-5";

/// Runs `git-ai checkpoint hermes` the way the Hermes plugin does for one hook.
fn checkpoint(repo: &TestRepo, event: &str, tool: &str, call_id: &str, args: Value) {
    let hook_input = json!({
        "hook_event_name": event,
        "session_id": SESSION_ID,
        "tool_name": tool,
        "tool_call_id": call_id,
        "tool_args": args,
        "cwd": repo.canonical_path().to_string_lossy(),
        "model": format!("anthropic/{MODEL}"),
    })
    .to_string();
    repo.git_ai(&["checkpoint", "hermes", "--hook-input", &hook_input])
        .unwrap_or_else(|e| panic!("{tool} {event} checkpoint should succeed: {e}"));
}

/// Pre hook, then the edit, then post hook, as Hermes runs one tool call.
fn tool_call(repo: &TestRepo, tool: &str, call_id: &str, args: Value, edit: impl FnOnce()) {
    checkpoint(repo, "pre_tool_call", tool, call_id, args.clone());
    edit();
    checkpoint(repo, "post_tool_call", tool, call_id, args);
}

/// A tool-use id that only `repo` sends. The daemon keys a bash call by session
/// id and tool-use id alone, and every test on one daemon reaches the same map,
/// so a shared id lets two tests overwrite each other's snapshot.
fn unique_call_id(repo: &TestRepo) -> String {
    format!(
        "call-{}",
        repo.canonical_path().file_name().unwrap().to_string_lossy()
    )
}

fn assert_note_names_hermes_session(commit: &crate::repos::test_repo::NewCommit) {
    assert_eq!(commit.authorship_log.metadata.sessions.len(), 1);
    let session = commit
        .authorship_log
        .metadata
        .sessions
        .values()
        .next()
        .expect("session record should exist");
    assert_eq!(session.agent_id.tool, "hermes");
    assert_eq!(session.agent_id.id, SESSION_ID);
    assert_eq!(session.agent_id.model, MODEL);
}

#[test]
fn test_hermes_write_file_edit_is_ai_and_user_edit_between_calls_stays_human() {
    let repo = TestRepo::new();
    let path = repo.canonical_path().join("notes.txt");
    let args = json!({ "path": path.to_string_lossy() });

    fs::write(&path, "head\nmid\ntail\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("notes.txt");
    file.assert_committed_lines(lines![
        "head".unattributed_human(),
        "mid".unattributed_human(),
        "tail".unattributed_human(),
    ]);

    tool_call(&repo, "write_file", "call-1", args.clone(), || {
        fs::write(&path, "head\nai one\nmid\ntail\n").unwrap();
    });
    // The user edits between two tool calls and fires no checkpoint. The line
    // sits apart from the AI lines: git-ai gives an unattributed line that
    // touches AI lines to the AI at commit time.
    fs::write(&path, "head\nai one\nmid\ntail\nuser line\n").unwrap();
    tool_call(&repo, "write_file", "call-2", args, || {
        fs::write(&path, "head\nai one\nai two\nmid\ntail\nuser line\n").unwrap();
    });

    let commit = repo.stage_all_and_commit("Hermes edits").unwrap();
    file.assert_committed_lines(lines![
        "head".unattributed_human(),
        "ai one".ai(),
        "ai two".ai(),
        "mid".unattributed_human(),
        "tail".unattributed_human(),
        "user line".unattributed_human(),
    ]);
    assert_note_names_hermes_session(&commit);
}

#[test]
fn test_hermes_patch_v4a_edit_is_ai() {
    let repo = TestRepo::new();
    let path = repo.canonical_path().join("lib.txt");

    fs::write(&path, "alpha\nbeta\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("lib.txt");
    file.assert_committed_lines(lines![
        "alpha".unattributed_human(),
        "beta".unattributed_human(),
    ]);

    // The patch names a relative path, which Hermes anchors on the session cwd.
    let args = json!({
        "patch": "*** Begin Patch\n*** Update File: lib.txt\n@@\n alpha\n+ai line\n beta\n*** End Patch"
    });
    tool_call(&repo, "patch", "call-1", args, || {
        fs::write(&path, "alpha\nai line\nbeta\n").unwrap();
    });

    let commit = repo.stage_all_and_commit("Hermes patch").unwrap();
    file.assert_committed_lines(lines![
        "alpha".unattributed_human(),
        "ai line".ai(),
        "beta".unattributed_human(),
    ]);
    assert_note_names_hermes_session(&commit);
}

#[test]
fn test_hermes_terminal_edit_is_ai() {
    let repo = TestRepo::new();
    let path = repo.canonical_path().join("log.txt");

    fs::write(&path, "base\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("log.txt");
    file.assert_committed_lines(lines!["base".unattributed_human()]);

    let args = json!({ "command": "echo 'from terminal' >> log.txt" });
    tool_call(&repo, "terminal", &unique_call_id(&repo), args, || {
        fs::write(&path, "base\nfrom terminal\n").unwrap();
    });

    let commit = repo.stage_all_and_commit("Hermes terminal").unwrap();
    file.assert_committed_lines(lines!["base".unattributed_human(), "from terminal".ai(),]);
    assert_note_names_hermes_session(&commit);
}

#[test]
fn test_hermes_execute_code_edit_is_ai() {
    let repo = TestRepo::new();
    let path = repo.canonical_path().join("script.txt");

    fs::write(&path, "base\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("script.txt");
    file.assert_committed_lines(lines!["base".unattributed_human()]);

    let args = json!({ "code": "open('script.txt', 'a').write('from code\\n')" });
    tool_call(&repo, "execute_code", &unique_call_id(&repo), args, || {
        fs::write(&path, "base\nfrom code\n").unwrap();
    });

    let commit = repo.stage_all_and_commit("Hermes execute_code").unwrap();
    file.assert_committed_lines(lines!["base".unattributed_human(), "from code".ai(),]);
    assert_note_names_hermes_session(&commit);
}
