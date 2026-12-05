//! Task13e B2-B4: the Cursor IDE, whose new agent host sends `transcript_path: null`
//! and `model: "headless"` on edit hooks (Cursor 3.32.25). Payload shape from the
//! captures of 2026-12-03, with made-up values.

use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::{DaemonTestScope, TestRepo};
use crate::transcript_catch_up::{
    append, assert_fully_read_for, drain, repo_without_sweep, session_events,
};
use git_ai::sqlite::open_with_memory_limits;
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

fn commit_label(repo: &TestRepo) -> String {
    let commit = repo.stage_all_and_commit("Agent edit").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(crate::lines!["alpha".ai(), "beta".ai()]);
    let sessions = &commit.authorship_log.metadata.sessions;
    assert_eq!(sessions.len(), 1);
    let agent = &sessions.values().next().unwrap().agent_id;
    format!("{}::{}", agent.tool, agent.model)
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

// --- Line IDs (W53) ------------------------------------------------------------

#[test]
fn test_identical_lines_keep_their_own_ids_across_reads() {
    let repo = repo_without_sweep();
    agent_edit(&repo, |_| {}, json!({}));
    let path = transcript(&repo, CURSOR_ROOT, CONVERSATION);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let same = format!("{}\n", json!({"role": "assistant", "message": "ok"}));

    // Lines 2 and 3 hold no event, but they still count.
    let (blank, broken) = ("\n".to_string(), "{not json\n".to_string());
    append(&path, &[same.clone(), blank, broken, same.clone()]);
    hook(&repo, "stop", json!({}));
    drain(&repo);
    append(&path, &[same.clone(), same]);
    hook(&repo, "stop", json!({}));
    drain(&repo);

    let mut ids: Vec<_> = session_events(&repo)
        .into_iter()
        .map(|(id, _)| id.unwrap())
        .collect();
    ids.sort();
    assert_eq!(ids, ["line:1", "line:4", "line:5", "line:6"]);
}

// --- Tokens (W47) ---------------------------------------------------------------

fn turn_usage(repo: &TestRepo) -> Vec<(Option<String>, Value)> {
    let mut events = session_events(repo);
    events.retain(|(_, event)| event["type"] == "cursor.turn_usage");
    events
}

/// A session with one edit and a transcript, whose turns end with `stops`.
fn usage_after_stops(stops: &[Value]) -> Vec<(Option<String>, Value)> {
    let repo = repo_without_sweep();
    agent_edit(&repo, |_| {}, json!({}));
    write_lines(&transcript(&repo, CURSOR_ROOT, CONVERSATION), 1);
    for stop in stops {
        hook(&repo, "stop", stop.clone());
    }
    drain(&repo);
    turn_usage(&repo)
}

#[test]
fn test_a_turns_tokens_are_recorded_once_with_its_id() {
    let stop = |turn: &str, model: &str| {
        json!({
            "generation_id": turn, "model": model, "user_email": "a@example.com",
            "input_tokens": 31464, "output_tokens": 120,
            "cache_read_tokens": 31104, "cache_write_tokens": 0,
        })
    };
    let tokens = json!({
        "type": "cursor.turn_usage", "turn_id": "turn-1", "model": "grok-4.6",
        "input_tokens": 31464, "output_tokens": 120,
        "cache_read_tokens": 31104, "cache_write_tokens": 0,
    });
    let mut headless = tokens.clone();
    headless["turn_id"] = json!("turn-2");
    headless.as_object_mut().unwrap().remove("model");

    let first = stop("turn-1", "grok-4.6");
    assert_eq!(
        usage_after_stops(&[first.clone(), first, stop("turn-2", "headless")]),
        [
            (Some("turn-1".to_string()), tokens),
            (Some("turn-2".to_string()), headless),
        ]
    );
}

#[test]
fn test_absent_tokens_are_never_recorded_as_zero() {
    let empty = [
        json!({}),
        json!({"input_tokens": null, "output_tokens": "12"}),
        json!({"input_tokens": 0, "output_tokens": 0}),
        json!({"input_tokens": 5, "generation_id": null}),
    ];
    assert_eq!(usage_after_stops(&empty), []);

    let partial = json!({"generation_id": "turn-1", "output_tokens": 7});
    let expected = json!({"type": "cursor.turn_usage", "turn_id": "turn-1", "output_tokens": 7});
    assert_eq!(
        usage_after_stops(&[partial]),
        [(Some("turn-1".to_string()), expected)]
    );
}

/// The same privacy rule as for transcripts.
#[test]
fn test_tokens_of_a_chat_without_an_edit_are_not_recorded() {
    let repo = repo_without_sweep();
    let path = transcript(&repo, CURSOR_ROOT, CONVERSATION);
    write_lines(&path, 1);
    let stop = json!({"transcript_path": path, "input_tokens": 5, "output_tokens": 7});
    hook(&repo, "stop", stop);
    drain(&repo);
    assert_eq!(session_events(&repo), []);
}

// --- Model from Cursor's tracking database (W46) -------------------------------

fn tracking_db(repo: &TestRepo) -> PathBuf {
    repo.test_home_path()
        .join(".cursor/ai-tracking/ai-code-tracking.db")
}

const TRACKING_SCHEMA: &str = "CREATE TABLE ai_code_hashes (hash TEXT PRIMARY KEY, \
    source TEXT NOT NULL, fileExtension TEXT, fileName TEXT, requestId TEXT, \
    conversationId TEXT, timestamp INTEGER, model TEXT, createdAt INTEGER NOT NULL);";

fn create_tracking_db(repo: &TestRepo, schema: &str) {
    let path = tracking_db(repo);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    open_with_memory_limits(path)
        .unwrap()
        .execute_batch(schema)
        .unwrap();
}

fn add_tracking_row(repo: &TestRepo, conversation: &str, file: &Path, model: Option<&str>) {
    add_tracking_row_at(&tracking_db(repo), conversation, file, model);
}

fn add_tracking_row_at(db: &Path, conversation: &str, file: &Path, model: Option<&str>) {
    let db = open_with_memory_limits(db).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    db.execute(
        "INSERT INTO ai_code_hashes (hash, source, fileName, conversationId, model, createdAt) \
         VALUES (lower(hex(randomblob(8))), 'composer', ?1, ?2, ?3, ?4)",
        (file.to_string_lossy().to_string(), conversation, model, now),
    )
    .unwrap();
}

/// The label of one `headless` edit, when the tracking database holds `models`, in
/// this order, for this conversation and file.
fn label_with_tracked_models(models: &[Option<&str>]) -> String {
    let repo = TestRepo::new();
    create_tracking_db(&repo, TRACKING_SCHEMA);
    agent_edit(
        &repo,
        |file| {
            // Another conversation's row for the same file is never used.
            add_tracking_row(&repo, "another", file, Some("other-model"));
            for model in models {
                add_tracking_row(&repo, CONVERSATION, file, *model);
            }
        },
        json!({}),
    );
    commit_label(&repo)
}

#[test]
fn test_headless_edit_uses_the_one_tracked_model() {
    for models in [
        &[Some("grok-4.6")][..],
        &[Some("grok-4.6"), Some("grok-4.6")],
        &[Some("default"), Some("grok-4.6"), None],
    ] {
        assert_eq!(label_with_tracked_models(models), "cursor::grok-4.6");
    }
}

#[test]
fn test_headless_edit_without_a_real_tracked_model_is_unknown() {
    for models in [&[][..], &[Some("default")], &[None]] {
        assert_eq!(label_with_tracked_models(models), "cursor::unknown");
    }
}

/// Founder decision, 2026-12-03: when a chat names more than one model, record the
/// best one available, not `unknown`.
#[test]
fn test_two_tracked_models_give_the_newest() {
    for (older, newer) in [("grok-4.6", "grok-4.7"), ("grok-4.7", "grok-4.6")] {
        assert_eq!(
            label_with_tracked_models(&[Some(older), Some(newer)]),
            format!("cursor::{newer}")
        );
    }
}

#[test]
fn test_a_real_hook_model_wins_over_the_database() {
    let repo = TestRepo::new();
    create_tracking_db(&repo, TRACKING_SCHEMA);
    agent_edit(
        &repo,
        |file| add_tracking_row(&repo, CONVERSATION, file, Some("grok-4.6")),
        json!({"model": "grok-4.7"}),
    );
    assert_eq!(commit_label(&repo), "cursor::grok-4.7");
}

#[test]
fn test_an_unexpected_tracking_database_gives_unknown() {
    let without_model = TRACKING_SCHEMA.replace("model TEXT, ", "");
    for schema in [
        "CREATE TABLE something_else (id INTEGER);",
        without_model.as_str(),
    ] {
        let repo = TestRepo::new();
        create_tracking_db(&repo, schema);
        agent_edit(&repo, |_| {}, json!({}));
        assert_eq!(commit_label(&repo), "cursor::unknown");
    }

    let repo = TestRepo::new();
    fs::create_dir_all(tracking_db(&repo).parent().unwrap()).unwrap();
    fs::write(tracking_db(&repo), "not a database").unwrap();
    agent_edit(&repo, |_| {}, json!({}));
    assert_eq!(commit_label(&repo), "cursor::unknown");

    let repo = TestRepo::new();
    agent_edit(&repo, |_| {}, json!({}));
    assert_eq!(commit_label(&repo), "cursor::unknown");
    assert!(!tracking_db(&repo).exists(), "never created by us");
}

/// The lab run of 2026-12-03: Cursor wrote its row 128 ms after the file, just as
/// the hook looked.
#[test]
fn test_a_row_written_while_the_hook_runs_is_found() {
    let repo = TestRepo::new();
    create_tracking_db(&repo, TRACKING_SCHEMA);
    let mut cursor = None;
    agent_edit(
        &repo,
        |file| {
            let (db, file) = (tracking_db(&repo), file.to_path_buf());
            cursor = Some(std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(400));
                add_tracking_row_at(&db, CONVERSATION, &file, Some("grok-4.6"));
            }));
        },
        json!({}),
    );
    cursor.unwrap().join().unwrap();
    assert_eq!(commit_label(&repo), "cursor::grok-4.6");
}

/// The user switched models in one chat and edits the same file again.
#[test]
fn test_after_a_model_switch_this_edits_own_row_wins() {
    // (this edit's row, the label)
    for (new_row, label) in [
        (Some("grok-4.7"), "cursor::grok-4.7"),
        // No row for this edit, or one without a model: the chat's latest model.
        (None, "cursor::grok-4.6"),
        (Some("default"), "cursor::grok-4.6"),
    ] {
        let repo = TestRepo::new();
        create_tracking_db(&repo, TRACKING_SCHEMA);
        let file = repo.canonical_path().join("a.txt");
        let other_file = repo.canonical_path().join("other.txt");
        add_tracking_row(&repo, CONVERSATION, &file, Some("grok-4.5"));
        add_tracking_row(&repo, CONVERSATION, &other_file, Some("grok-4.6"));
        std::thread::sleep(std::time::Duration::from_millis(20));
        agent_edit(
            &repo,
            |file| {
                if new_row.is_some() {
                    add_tracking_row(&repo, CONVERSATION, file, new_row);
                }
            },
            json!({}),
        );
        assert_eq!(commit_label(&repo), label, "{new_row:?}");
    }
}

/// Cursor is in the middle of a write that doesn't finish: don't trust the file.
#[test]
fn test_a_tracking_database_being_written_gives_unknown() {
    let repo = TestRepo::new();
    create_tracking_db(&repo, TRACKING_SCHEMA);
    let mut writer = None;
    agent_edit(
        &repo,
        |file| {
            add_tracking_row(&repo, CONVERSATION, file, Some("grok-4.6"));
            let db = open_with_memory_limits(tracking_db(&repo)).unwrap();
            db.execute_batch("BEGIN EXCLUSIVE; UPDATE ai_code_hashes SET model = 'half-written';")
                .unwrap();
            writer = Some(db);
        },
        json!({}),
    );
    writer.unwrap().execute_batch("ROLLBACK;").unwrap();
    assert_eq!(commit_label(&repo), "cursor::unknown");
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
