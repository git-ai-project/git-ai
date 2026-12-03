//! Task13e B2-B4: the Cursor IDE, whose new agent host sends `transcript_path: null`
//! and `model: "headless"` on edit hooks (Cursor 3.32.25). Payload shape from the
//! captures of 2026-12-03, with made-up values.

use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::{DaemonTestScope, TestRepo};
use crate::transcript_catch_up::{append, assert_fully_read_for, drain, repo_without_sweep};
use git_ai::streams::StreamsDatabase;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const CONVERSATION: &str = "0c1d2e3f-task13e";
const CURSOR_ROOT: &str = ".cursor";
const AGENT_HOST_ROOT: &str = ".grok/agent-host-daemon";

fn hook(repo: &TestRepo, event: &str, fields: Value) {
    let mut payload = json!({
        "conversation_id": CONVERSATION,
        "generation_id": CONVERSATION,
        "workspace_roots": [repo.canonical_path()],
        "hook_event_name": event,
        "model": "headless",
        "model_id": "headless",
        "cursor_version": "headless",
        "transcript_path": null,
    });
    for (key, value) in fields.as_object().unwrap() {
        payload[key] = value.clone();
    }
    repo.git_ai_with_stdin(
        &["checkpoint", "cursor", "--hook-input", "stdin"],
        payload.to_string().as_bytes(),
    )
    .unwrap_or_else(|error| panic!("cursor {event} hook failed: {error}"));
}

/// The agent writes `a.txt`; both edit hooks fire.
fn agent_edit(repo: &TestRepo, before_after_hook: impl FnOnce(&Path), fields: Value) {
    let file = repo.canonical_path().join("a.txt");
    let mut fields = fields;
    fields["tool_name"] = json!("Write");
    fields["tool_use_id"] = json!("write-1");
    fields["tool_input"] = json!({"file_path": file});
    hook(repo, "preToolUse", fields.clone());
    fs::write(&file, "alpha\nbeta\n").unwrap();
    before_after_hook(&file);
    hook(repo, "postToolUse", fields);
}

// --- Transcripts (W24) -------------------------------------------------------

/// Cursor's folder name for a workspace: runs of other characters become one `-`.
fn transcript(repo: &TestRepo, root: &str, conversation: &str) -> PathBuf {
    let workspace = repo.canonical_path().to_string_lossy().to_string();
    let mut project = String::new();
    for character in workspace.chars() {
        if character.is_ascii_alphanumeric() {
            project.push(character);
        } else if !project.is_empty() && !project.ends_with('-') {
            project.push('-');
        }
    }
    repo.test_home_path()
        .join(root)
        .join("projects")
        .join(project.trim_end_matches('-'))
        .join("agent-transcripts")
        .join(conversation)
        .join(format!("{conversation}.jsonl"))
}

fn write_lines(path: &Path, count: usize) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let lines: Vec<String> = (0..count)
        .map(|n| {
            let text = json!([{"type": "text", "text": format!("line {n}")}]);
            format!(
                "{}\n",
                json!({"role": "assistant", "message": {"content": text}})
            )
        })
        .collect();
    append(path, &lines);
}

fn tracked_count(repo: &TestRepo) -> usize {
    let db = repo
        .daemon_home_path()
        .join(".git-ai/internal/transcripts-db");
    StreamsDatabase::open(db)
        .unwrap()
        .all_streams()
        .unwrap()
        .len()
}

/// I2 (3.32.24): `null` on every edit hook; `stop` names the transcript.
#[test]
fn test_stop_registers_the_transcript_it_names() {
    let repo = repo_without_sweep();
    agent_edit(&repo, |_| {}, json!({}));
    drain(&repo);
    assert_eq!(tracked_count(&repo), 0);

    // Not where the built path would look, so only the reported path can find it.
    let path = transcript(&repo, CURSOR_ROOT, CONVERSATION).with_file_name("named-by-cursor.jsonl");
    write_lines(&path, 3);
    let stop = json!({"transcript_path": path, "model": "grok-4.6"});
    hook(&repo, "stop", stop.clone());
    drain(&repo);
    assert_fully_read_for(&repo, "cursor", &path, 3);

    // The next message: only the new lines are read, and nothing twice.
    write_lines(&path, 2);
    hook(&repo, "stop", stop.clone());
    hook(&repo, "stop", stop);
    drain(&repo);
    assert_fully_read_for(&repo, "cursor", &path, 5);
}

/// I2b (3.32.25): `null` even on `stop`, and the file is under the new host's root.
#[test]
fn test_stop_finds_the_conversations_own_transcript_when_none_is_named() {
    for root in [AGENT_HOST_ROOT, CURSOR_ROOT] {
        let repo = repo_without_sweep();
        // Another conversation in the same project folder is never touched.
        write_lines(&transcript(&repo, root, "another-conversation"), 4);
        agent_edit(&repo, |_| {}, json!({}));
        drain(&repo);
        assert_eq!(tracked_count(&repo), 0);

        let path = transcript(&repo, root, CONVERSATION);
        write_lines(&path, 3);
        hook(&repo, "stop", json!({}));
        hook(&repo, "stop", json!({}));
        drain(&repo);
        assert_eq!(tracked_count(&repo), 1);
        assert_fully_read_for(&repo, "cursor", &path, 3);

        repo.stage_all_and_commit("Nothing new to read").unwrap();
        repo.filename("a.txt")
            .assert_committed_lines(crate::lines!["alpha".ai(), "beta".ai()]);
        drain(&repo);
        assert_fully_read_for(&repo, "cursor", &path, 3);
    }
}

#[test]
fn test_commit_finds_the_transcript_when_stop_never_fires() {
    let repo = repo_without_sweep();
    agent_edit(&repo, |_| {}, json!({}));
    drain(&repo);
    let path = transcript(&repo, AGENT_HOST_ROOT, CONVERSATION);
    write_lines(&path, 3);
    repo.stage_all_and_commit("After the turn").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(crate::lines!["alpha".ai(), "beta".ai()]);
    drain(&repo);
    assert_fully_read_for(&repo, "cursor", &path, 3);
}

/// `stop` fires for every chat. One that edited no tracked repo stays private.
#[test]
fn test_stop_without_an_edit_reads_nothing() {
    let repo = repo_without_sweep();
    let path = transcript(&repo, CURSOR_ROOT, CONVERSATION);
    write_lines(&path, 3);
    hook(&repo, "stop", json!({"transcript_path": path}));
    hook(&repo, "stop", json!({}));
    drain(&repo);
    assert_eq!(tracked_count(&repo), 0);
}

/// The ID becomes a folder name, so it must not be able to leave its folder.
#[test]
fn test_a_conversation_id_that_is_a_path_is_not_followed() {
    let repo = repo_without_sweep();
    let id = "../another-conversation";
    write_lines(&transcript(&repo, CURSOR_ROOT, "another-conversation"), 2);
    agent_edit(&repo, |_| {}, json!({"conversation_id": id}));
    hook(&repo, "stop", json!({"conversation_id": id}));
    drain(&repo);
    assert_eq!(tracked_count(&repo), 0);
}

// --- Installer -------------------------------------------------------------

#[test]
fn test_install_adds_stop_and_keeps_other_hooks() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    let path = repo.test_home_path().join(".cursor/hooks.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let other = json!({"command": "/opt/numbat/numbat hook"});
    let ours = json!({"command": "/old/git-ai checkpoint cursor --hook-input stdin"});
    // An install from before this change, next to another vendor's hooks.
    let before = json!({"version": 1, "hooks": {
        "preToolUse": [other, ours], "postToolUse": [ours], "stop": [other],
        "beforeReadFile": [other],
    }});
    fs::write(&path, before.to_string()).unwrap();
    let run = |name: &str| -> Value {
        let output = repo
            .git_ai_command_without_pre_sync_for_test(&[name], &[])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap()
    };

    let installed = run("install-hooks");
    for event in ["preToolUse", "postToolUse", "stop"] {
        let commands: Vec<&str> = installed["hooks"][event]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|hook| hook["command"].as_str())
            .filter(|command| command.contains("checkpoint cursor"))
            .collect();
        assert_eq!(commands.len(), 1, "{event}");
        assert!(!commands[0].starts_with("/old/"), "{event}");
    }
    for event in ["preToolUse", "stop", "beforeReadFile"] {
        assert_eq!(installed["hooks"][event][0], other, "{event}");
    }

    let removed = run("uninstall-hooks");
    assert_eq!(
        removed["hooks"],
        json!({"preToolUse": [other], "postToolUse": [], "stop": [other], "beforeReadFile": [other]})
    );
}
