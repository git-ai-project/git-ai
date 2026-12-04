//! Task13e A2/A3: Antigravity's own hooks. Payloads and transcript records have
//! the shape captured from `agy` 1.5.22 (step 0), with made-up values.

use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::{NewCommit, TestRepo};
use crate::test_utils::isolated_metrics_db_path;
use crate::transcript_catch_up::{append, assert_fully_read_for, drain, repo_without_sweep};
use git_ai::metrics::MetricEvent;
use git_ai::metrics::attrs::attr_pos;
use git_ai::metrics::db::MetricsDatabase;
use git_ai::metrics::events::checkpoint_pos;
use git_ai::metrics::types::MetricEventId;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CONVERSATION: &str = "task13e-conversation";
const MODEL: &str = "gemini-4-hydrogen-high";

fn transcript_path(repo: &TestRepo) -> PathBuf {
    repo.test_home_path()
        .join(".gemini/antigravity-cli/brain")
        .join(CONVERSATION)
        .join(".system_generated/logs/transcript.jsonl")
}

fn write_transcript(repo: &TestRepo, records: &[Value]) {
    let path = transcript_path(repo);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text: String = records.iter().map(|record| format!("{record}\n")).collect();
    fs::write(path, text).unwrap();
}

/// A model response that calls `tools`, as the transcript records it.
fn planner_record(step_index: u64, model: Option<&str>, tools: &[&str]) -> Value {
    let calls: Vec<Value> = tools
        .iter()
        .map(|name| json!({"name": name, "args": {}}))
        .collect();
    let mut record = json!({
        "step_index": step_index, "type": "PLANNER_RESPONSE", "source": "MODEL",
        "status": "DONE", "created_at": "2026-12-03T08:40:28Z", "tool_calls": calls,
        "input_tokens": 10, "output_tokens": 5, "cache_read_tokens": 0,
    });
    if let Some(model) = model {
        record["model"] = json!(model);
    }
    record
}

/// One hook payload. `overrides` replaces top-level keys.
fn payload(repo: &TestRepo, event: &str, tool: &str, args: Value, overrides: Value) -> Value {
    let mut payload = json!({
        "hookEventName": event,
        "conversationId": CONVERSATION,
        "rootConversationId": CONVERSATION,
        "cwd": repo.canonical_path(),
        "workspacePaths": [repo.canonical_path()],
        "transcriptPath": transcript_path(repo),
        "artifactDirectoryPath": transcript_path(repo).ancestors().nth(3).unwrap(),
        "modelName": MODEL,
        "lastUserInput": "write the file",
        "stepIdx": 2,
        "toolCall": {"id": format!("{tool}-call"), "name": tool, "args": args},
    });
    if event == "PostToolUse" {
        payload["error"] = json!("");
        payload["result"] = json!("Created file.");
    }
    for (key, value) in overrides.as_object().unwrap() {
        payload[key] = value.clone();
    }
    payload
}

fn fire(repo: &TestRepo, payload: &Value) {
    repo.git_ai_with_stdin(
        &["checkpoint", "antigravity", "--hook-input", "stdin"],
        payload.to_string().as_bytes(),
    )
    .unwrap_or_else(|error| panic!("antigravity hook failed: {error}"));
}

/// One `write_file` call: before hook, the write, after hook.
fn agent_writes(repo: &TestRepo, file: &Path, content: &str, overrides: Value) {
    let args = json!({"Path": file, "Content": content, "Overwrite": true});
    for event in ["PreToolUse", "PostToolUse"] {
        if event == "PostToolUse" {
            fs::write(file, content).unwrap();
        }
        fire(
            repo,
            &payload(repo, event, "write_file", args.clone(), overrides.clone()),
        );
    }
}

fn agent_labels(commit: &NewCommit) -> Vec<String> {
    let mut labels: Vec<String> = commit
        .authorship_log
        .metadata
        .sessions
        .values()
        .map(|session| format!("{}::{}", session.agent_id.tool, session.agent_id.model))
        .collect();
    labels.sort();
    labels
}

/// Write one file with `overrides`, commit, and return the single agent label.
fn label_after_edit(repo: &TestRepo, overrides: Value) -> String {
    let file = repo.canonical_path().join("a.txt");
    agent_writes(repo, &file, "alpha\nbeta\n", overrides);
    let commit = repo.stage_all_and_commit("Agent edit").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(lines!["alpha".ai(), "beta".ai()]);
    let labels = agent_labels(&commit);
    assert_eq!(labels.len(), 1, "{labels:?}");
    labels.into_iter().next().unwrap()
}

#[test]
fn test_label_is_antigravity_and_the_hook_model() {
    let repo = TestRepo::new();
    assert_eq!(
        label_after_edit(&repo, json!({})),
        format!("antigravity::{MODEL}")
    );
}

#[test]
fn test_mode_words_and_no_model_are_unknown() {
    for model in [
        json!("auto"),
        json!("default"),
        json!("headless"),
        json!(""),
        json!(null),
    ] {
        let repo = TestRepo::new();
        assert_eq!(
            label_after_edit(&repo, json!({"modelName": model})),
            "antigravity::unknown"
        );
    }
}

/// The transcript has no call ID. The hook's `stepIdx` is the record's
/// `step_index` + 1 + the call's position in that record.
#[test]
fn test_model_falls_back_to_this_calls_own_transcript_record() {
    let repo = TestRepo::new();
    write_transcript(
        &repo,
        &[
            planner_record(1, Some("earlier-model"), &["write_file"]),
            planner_record(3, Some("this-model"), &["read_file", "write_file"]),
            planner_record(6, Some("later-model"), &["write_file"]),
        ],
    );
    assert_eq!(
        label_after_edit(&repo, json!({"modelName": "auto", "stepIdx": 5})),
        "antigravity::this-model"
    );
}

#[test]
fn test_another_calls_model_is_never_used() {
    for (records, step) in [
        // This call's record has no model; its neighbours do.
        (
            vec![
                planner_record(1, Some("earlier-model"), &["write_file"]),
                planner_record(3, None, &["write_file"]),
                planner_record(5, Some("later-model"), &["write_file"]),
            ],
            json!(4),
        ),
        // This call's record names a mode, not a model.
        (
            vec![planner_record(1, Some("auto"), &["write_file"])],
            json!(2),
        ),
        // The step is a different tool, so it isn't this call.
        (
            vec![planner_record(1, Some("other-model"), &["read_file"])],
            json!(2),
        ),
        // No record for this step yet.
        (
            vec![planner_record(1, Some("other-model"), &["write_file"])],
            json!(4),
        ),
        // The hook doesn't say which step it is.
        (
            vec![planner_record(1, Some("other-model"), &["write_file"])],
            json!(null),
        ),
    ] {
        let repo = TestRepo::new();
        write_transcript(&repo, &records);
        assert_eq!(
            label_after_edit(&repo, json!({"modelName": "auto", "stepIdx": step})),
            "antigravity::unknown"
        );
    }
}

/// The before-edit hook snapshots what the person typed, though no hook saw it.
#[test]
fn test_a_persons_earlier_edit_to_the_same_file_is_not_ai() {
    let repo = TestRepo::new();
    let file = repo.canonical_path().join("a.txt");
    fs::write(&file, "one\ntwo\n").unwrap();
    repo.stage_all_and_commit("Base").unwrap();
    repo.filename("a.txt").assert_committed_lines(lines![
        "one".unattributed_human(),
        "two".unattributed_human(),
    ]);

    // The person's line doesn't touch the agent's: unclaimed lines right next to an
    // AI block go to that AI for every agent (upstream edge recovery, W49).
    fs::write(&file, "person\none\ntwo\n").unwrap();
    agent_writes(&repo, &file, "person\none\ntwo\nagent\n", json!({}));
    repo.stage_all_and_commit("Both").unwrap();
    repo.filename("a.txt").assert_committed_lines(lines![
        "person".unattributed_human(),
        "one".unattributed_human(),
        "two".unattributed_human(),
        "agent".ai(),
    ]);
}

#[test]
fn test_a_line_the_person_saved_next_to_the_agents_stays_human() {
    let repo = TestRepo::new();
    let file = repo.canonical_path().join("a.txt");
    fs::write(&file, "person\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "a.txt"])
        .unwrap();
    agent_writes(&repo, &file, "person\nagent\n", json!({}));
    repo.stage_all_and_commit("Both").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(lines!["person".human(), "agent".ai()]);
}

#[test]
fn test_edit_file_tool_is_captured() {
    let repo = TestRepo::new();
    let file = repo.canonical_path().join("a.txt");
    fs::write(&file, "one\ntwo\n").unwrap();
    repo.stage_all_and_commit("Base").unwrap();
    repo.filename("a.txt").assert_committed_lines(lines![
        "one".unattributed_human(),
        "two".unattributed_human(),
    ]);

    let args = json!({"Path": file, "Target": "two", "Replacement": "TWO"});
    fire(
        &repo,
        &payload(&repo, "PreToolUse", "edit_file", args.clone(), json!({})),
    );
    fs::write(&file, "one\nTWO\n").unwrap();
    fire(
        &repo,
        &payload(&repo, "PostToolUse", "edit_file", args, json!({})),
    );
    repo.stage_all_and_commit("Edit").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(lines!["one".unattributed_human(), "TWO".ai()]);
}

#[test]
fn test_failed_edit_is_ignored() {
    let repo = TestRepo::new();
    let file = repo.canonical_path().join("a.txt");
    // The file changed for some other reason; the agent's edit itself failed.
    agent_writes(&repo, &file, "not the agent\n", json!({"error": "denied"}));
    let commit = repo.stage_all_and_commit("Failed edit").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(lines!["not the agent".unattributed_human()]);
    assert_eq!(agent_labels(&commit), Vec::<String>::new());
}

#[test]
fn test_edit_outside_cwd_goes_to_the_files_own_repo() {
    let repo = TestRepo::new();
    let open_folder = TestRepo::new();
    let label = label_after_edit(
        &repo,
        json!({
            "cwd": open_folder.canonical_path(),
            "workspacePaths": [open_folder.canonical_path()],
        }),
    );
    assert_eq!(label, format!("antigravity::{MODEL}"));
}

#[test]
fn test_shell_command_changes_are_captured_even_when_it_fails() {
    let repo = TestRepo::new();
    fs::write(repo.path().join("base.txt"), "base\n").unwrap();
    repo.stage_all_and_commit("Base").unwrap();
    repo.filename("base.txt")
        .assert_committed_lines(lines!["base".unattributed_human()]);

    let args = json!({"CommandLine": "echo shell > b.txt; false", "WaitMsBeforeAsync": 500});
    fire(
        &repo,
        &payload(&repo, "PreToolUse", "run_command", args.clone(), json!({})),
    );
    fs::write(repo.path().join("b.txt"), "shell\n").unwrap();
    let failed = json!({"error": "exit status 1"});
    fire(
        &repo,
        &payload(&repo, "PostToolUse", "run_command", args, failed),
    );
    let commit = repo.stage_all_and_commit("Shell").unwrap();
    repo.filename("b.txt")
        .assert_committed_lines(lines!["shell".ai()]);
    assert_eq!(agent_labels(&commit), [format!("antigravity::{MODEL}")]);
}

fn generic_record(step_index: u64, content: &str) -> String {
    let record = json!({
        "step_index": step_index, "type": "GENERIC", "source": "MODEL", "status": "DONE",
        "created_at": "2026-12-03T08:40:34Z", "content": content,
    });
    format!("{record}\n")
}

/// One edit, while the transcript holds only the response that made the call.
fn one_edit_with_transcript(repo: &TestRepo, tool: &str) -> PathBuf {
    write_transcript(repo, &[planner_record(1, Some(MODEL), &[tool])]);
    let file = repo.canonical_path().join("a.txt");
    if tool == "write_file" {
        agent_writes(repo, &file, "alpha\n", json!({}));
    } else {
        let args = json!({"CommandLine": "echo alpha > a.txt"});
        for event in ["PreToolUse", "PostToolUse"] {
            if event == "PostToolUse" {
                fs::write(&file, "alpha\n").unwrap();
            }
            fire(repo, &payload(repo, event, tool, args.clone(), json!({})));
        }
    }
    drain(repo);
    transcript_path(repo)
}

fn stop(repo: &TestRepo) {
    let mut payload = payload(repo, "Stop", "", json!({}), json!({"error": ""}));
    for key in ["toolCall", "stepIdx"] {
        payload.as_object_mut().unwrap().remove(key);
    }
    fire(repo, &payload);
    drain(repo);
}

#[test]
fn test_stop_reads_every_transcript_line_once() {
    for tool in ["write_file", "run_command"] {
        let repo = repo_without_sweep();
        let transcript = one_edit_with_transcript(&repo, tool);
        assert_fully_read_for(&repo, "antigravity", &transcript, 1);

        // Written after the last edit hook: the tool's result and the final reply.
        append(
            &transcript,
            &[
                generic_record(2, "Created file."),
                generic_record(3, "Done"),
            ],
        );
        stop(&repo);
        assert_fully_read_for(&repo, "antigravity", &transcript, 3);
        stop(&repo);
        assert_fully_read_for(&repo, "antigravity", &transcript, 3);
    }
}

/// A turn that ends in a service error fires no `Stop` hook.
#[test]
fn test_commit_reads_the_rest_when_stop_never_fires() {
    let repo = repo_without_sweep();
    let transcript = one_edit_with_transcript(&repo, "write_file");
    append(&transcript, &[generic_record(2, "Created file.")]);
    repo.stage_all_and_commit("After the turn").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(lines!["alpha".ai()]);
    drain(&repo);
    assert_fully_read_for(&repo, "antigravity", &transcript, 2);
}

/// Fire one before/after hook pair with `envs` set on the hook process, and return
/// the AI checkpoint events it recorded.
fn recorded_checkpoints(tool: &str, overrides: Value, envs: &[(&str, &str)]) -> Vec<MetricEvent> {
    let (_db_dir, db_path) = isolated_metrics_db_path();
    let repo = TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", &db_path)]);
    let file = repo.canonical_path().join("a.txt");
    let args = json!({"Path": file, "CommandLine": "echo alpha > a.txt"});
    for event in ["PreToolUse", "PostToolUse"] {
        if event == "PostToolUse" {
            fs::write(&file, "alpha\n").unwrap();
        }
        let input = payload(&repo, event, tool, args.clone(), overrides.clone()).to_string();
        repo.git_ai_with_env(&["checkpoint", "antigravity", "--hook-input", &input], envs)
            .unwrap();
    }
    repo.stage_all_and_commit("Agent edit").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(lines!["alpha".ai()]);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let events: Vec<MetricEvent> = MetricsDatabase::open_at_path(Path::new(&db_path))
            .unwrap()
            .get_metric_history(0, None, &[MetricEventId::Checkpoint as u16])
            .unwrap()
            .into_iter()
            .map(|record| record.event)
            .filter(|event| event.values[&checkpoint_pos::KIND.to_string()] == "ai_agent")
            .collect();
        if !events.is_empty() {
            return events;
        }
        assert!(Instant::now() < deadline, "no checkpoint event recorded");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn test_checkpoints_carry_the_hooks_step_next_to_the_call_id() {
    for tool in ["write_file", "run_command"] {
        for event in recorded_checkpoints(tool, json!({"stepIdx": 12}), &[]) {
            assert_eq!(event.values[&checkpoint_pos::STEP.to_string()], "step:12");
            assert_eq!(
                event.values[&checkpoint_pos::TOOL_USE_ID.to_string()],
                format!("{tool}-call")
            );
        }
    }
}

#[test]
fn test_no_usable_step_sends_no_step() {
    for step in [Value::Null, json!("12"), json!(-1)] {
        for event in recorded_checkpoints("write_file", json!({"stepIdx": step}), &[]) {
            assert!(!event.values.contains_key(&checkpoint_pos::STEP.to_string()));
        }
    }
}

#[test]
fn test_checkpoints_name_the_surface_only_when_it_is_known() {
    let ide = [("ANTIGRAVITY_VSCODE_HOST", "any value")];
    let cases = [
        ("antigravity-cli", false, Some("terminal")),
        ("antigravity", false, Some("antigravity-desktop")),
        ("antigravity", true, Some("antigravity-ide")),
        ("antigravity-next", true, None),
    ];
    for (folder, in_ide, expected) in cases {
        let envs = if in_ide { &ide[..] } else { &[] };
        let path = format!("/home/u/.gemini/{folder}/brain/conv/transcript.jsonl");
        for event in recorded_checkpoints("write_file", json!({"transcriptPath": path}), envs) {
            let surface = event.attrs.get(&attr_pos::HOST_SURFACE.to_string());
            assert_eq!(surface.and_then(Value::as_str), expected, "{folder}");
        }
    }
}
