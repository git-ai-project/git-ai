use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use crate::test_utils::fixture_path;
use git_ai::authorship::working_log::{Checkpoint, CheckpointKind};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

fn tempdir_outside_git() -> tempfile::TempDir {
    if let Ok(dir) = tempfile::tempdir()
        && git_ai::git::repo_state::worktree_root_for_path(dir.path()).is_none()
    {
        return dir;
    }
    #[cfg(unix)]
    if let Ok(dir) = tempfile::tempdir_in("/tmp")
        && git_ai::git::repo_state::worktree_root_for_path(dir.path()).is_none()
    {
        return dir;
    }
    let mut cursor = std::env::temp_dir();
    while let Some(parent) = cursor.parent().map(Path::to_path_buf) {
        if git_ai::git::repo_state::worktree_root_for_path(&parent).is_none()
            && let Ok(dir) = tempfile::tempdir_in(&parent)
        {
            return dir;
        }
        cursor = parent;
    }
    panic!("could not allocate a temporary directory outside any Git worktree")
}

fn copy_fixture_to_temp(name: &str) -> (tempfile::TempDir, PathBuf) {
    let temp_dir = tempfile::tempdir().unwrap();
    let session_path = temp_dir.path().join(name);
    fs::copy(fixture_path(name), &session_path).unwrap();
    (temp_dir, session_path)
}

fn read_checkpoints(repo: &TestRepo) -> Vec<Checkpoint> {
    let working_logs_dir = repo.path().join(".git").join("ai").join("working_logs");
    let mut checkpoints = Vec::new();

    let entries = fs::read_dir(&working_logs_dir).expect("working_logs directory should exist");
    for entry in entries.filter_map(|entry| entry.ok()) {
        let checkpoints_path = entry.path().join("checkpoints.jsonl");
        if !checkpoints_path.exists() {
            continue;
        }

        let content = fs::read_to_string(&checkpoints_path).expect("read checkpoints.jsonl");
        checkpoints.extend(
            content
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| {
                    serde_json::from_str::<Checkpoint>(line).expect("parse checkpoint line")
                }),
        );
    }

    checkpoints
}

fn append_assistant_message(session_path: &Path, provider: &str, model: &str, text: &str) {
    let content = fs::read_to_string(session_path).expect("read Pi session fixture");
    let next_parent = content
        .lines()
        .rev()
        .find_map(|line| {
            let value: serde_json::Value = serde_json::from_str(line).ok()?;
            value.get("id")?.as_str().map(|id| id.to_string())
        })
        .expect("session should contain at least one entry");

    let new_entry = json!({
        "type": "message",
        "id": "ffff6666",
        "parentId": next_parent,
        "timestamp": "2026-03-31T11:00:00.000Z",
        "message": {
            "role": "assistant",
            "provider": provider,
            "model": model,
            "content": [
                {"type": "text", "text": text}
            ],
            "timestamp": 1774954800000i64
        }
    });

    let mut next_content = content;
    if !next_content.ends_with('\n') {
        next_content.push('\n');
    }
    next_content.push_str(&serde_json::to_string(&new_entry).unwrap());
    next_content.push('\n');
    fs::write(session_path, next_content).expect("append assistant message");
}

#[test]
#[ignore] // DISABLED: transcript enrichment removed
#[serial_test::serial]
fn test_pi_before_edit_checkpoint_via_cli_creates_human_checkpoint() {
    let repo = TestRepo::new();
    let repo_root = repo.canonical_path();
    let file_path = repo_root.join("src").join("main.rs");
    fs::create_dir_all(file_path.parent().unwrap()).unwrap();
    fs::write(&file_path, "fn main() {}\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();

    let (_temp_dir, session_path) = copy_fixture_to_temp("pi-session-simple.jsonl");

    let hook_input = json!({
        "hook_event_name": "before_edit",
        "session_id": "pi-session-123",
        "session_path": session_path,
        "cwd": repo_root.to_string_lossy().to_string(),
        "model": "anthropic/claude-sonnet-4-5",
        "tool_name": "edit",
        "tool_name_raw": "edit",
        "will_edit_filepaths": [file_path.to_string_lossy().to_string()],
        "dirty_files": {
            file_path.to_string_lossy().to_string(): "fn main() {}\n"
        }
    })
    .to_string();

    repo.git_ai(&["checkpoint", "pi", "--hook-input", &hook_input])
        .unwrap();

    fs::write(&file_path, "fn main() { println!(\"human\"); }\n").unwrap();
    let commit = repo.stage_all_and_commit("Human Pi edit").unwrap();

    let mut file = repo.filename("src/main.rs");
    file.assert_lines_and_blame(crate::lines!["fn main() { println!(\"human\"); }".human(),]);
    assert_eq!(
        commit.authorship_log.attestations.len(),
        0,
        "Pi before_edit checkpoints should keep subsequent manual edits human-authored"
    );
}

#[test]
#[ignore] // DISABLED: transcript enrichment removed
#[serial_test::serial]
fn test_pi_after_edit_checkpoint_via_cli_creates_ai_checkpoint() {
    let repo = TestRepo::new();
    let repo_root = repo.canonical_path();
    let file_path = repo_root.join("src").join("main.rs");
    fs::create_dir_all(file_path.parent().unwrap()).unwrap();
    fs::write(&file_path, "fn main() {}\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();

    let (_temp_dir, session_path) = copy_fixture_to_temp("pi-session-tool.jsonl");
    fs::write(&file_path, "fn main() { println!(\"pi\"); }\n").unwrap();

    let hook_input = json!({
        "hook_event_name": "after_edit",
        "session_id": "pi-session-456",
        "session_path": session_path,
        "cwd": repo_root.to_string_lossy().to_string(),
        "model": "",
        "tool_name": "edit",
        "tool_name_raw": "edit",
        "edited_filepaths": [file_path.to_string_lossy().to_string()],
        "dirty_files": {
            file_path.to_string_lossy().to_string(): "fn main() { println!(\"pi\"); }\n"
        }
    })
    .to_string();

    repo.git_ai(&["checkpoint", "pi", "--hook-input", &hook_input])
        .unwrap();
    repo.sync_daemon_force();

    let checkpoints = read_checkpoints(&repo);
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].kind, CheckpointKind::AiAgent);
    // At checkpoint time, model stays "unknown" — file-based transcript reads
    // are skipped during checkpointing. Model resolution happens at commit time
    // via update_prompts_to_latest.
    assert_eq!(checkpoints[0].agent_id.as_ref().unwrap().model, "unknown");
    // Transcript field removed from Checkpoint struct
    assert_eq!(
        checkpoints[0]
            .agent_metadata
            .as_ref()
            .and_then(|metadata| metadata.get("tool_name_raw"))
            .map(String::as_str),
        Some("edit")
    );

    // After commit, post-commit hook reads the transcript file and resolves the model
    let commit = repo.stage_all_and_commit("pi edit").unwrap();
    let sessions: Vec<_> = commit.authorship_log.metadata.sessions.values().collect();
    assert_eq!(sessions.len(), 1);
    assert_eq!(
        sessions[0].agent_id.model, "claude-sonnet-4-5",
        "Model should be resolved from transcript at commit time"
    );
}

#[test]
#[ignore] // DISABLED: transcript enrichment removed
#[serial_test::serial]
fn test_pi_post_commit_resyncs_latest_session_transcript() {
    let mut repo = TestRepo::new();
    repo.patch_git_ai_config(|patch| {
        patch.exclude_prompts_in_repositories = Some(vec![]);
    });

    let repo_root = repo.canonical_path();
    let file_path = repo_root.join("src").join("main.rs");
    fs::create_dir_all(file_path.parent().unwrap()).unwrap();
    fs::write(&file_path, "fn main() {}\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();

    let (_temp_dir, session_path) = copy_fixture_to_temp("pi-session-simple.jsonl");
    fs::write(&file_path, "fn main() { println!(\"updated\"); }\n").unwrap();

    let hook_input = json!({
        "hook_event_name": "after_edit",
        "session_id": "pi-session-123",
        "session_path": session_path,
        "cwd": repo_root.to_string_lossy().to_string(),
        "model": "",
        "tool_name": "edit",
        "tool_name_raw": "edit",
        "edited_filepaths": [file_path.to_string_lossy().to_string()],
        "dirty_files": {
            file_path.to_string_lossy().to_string(): "fn main() { println!(\"updated\"); }\n"
        }
    })
    .to_string();

    repo.git_ai(&["checkpoint", "pi", "--hook-input", &hook_input])
        .unwrap();

    append_assistant_message(
        &session_path,
        "openai",
        "gpt-5",
        "RESYNC_TEST_MESSAGE: Pi prompt refresh appended this assistant update.",
    );

    let commit = repo
        .stage_all_and_commit("Commit with Pi transcript resync")
        .unwrap();

    let session_record = commit
        .authorship_log
        .metadata
        .sessions
        .values()
        .next()
        .expect("expected a session record");

    assert_eq!(session_record.agent_id.tool, "pi");
    assert_eq!(session_record.agent_id.model, "gpt-5");
    // Note: Messages field has been removed from SessionRecord
}

#[test]
fn test_pi_extension_hashline_parser_cases() {
    let isolated = tempdir_outside_git();
    let override_dir = isolated.path().join(".pi").join("agent");
    fs::create_dir_all(&override_dir).unwrap();
    fs::write(
        override_dir.join("git-ai.override.json"),
        json!({
            "version": 1,
            "tools": {
                "bash": { "kind": "ignore" },
                "custom_editor": {
                    "kind": "mutating",
                    "canonical": "edit",
                    "filepath_fields": ["target"]
                },
                "custom_rename": {
                    "kind": "mutating",
                    "canonical": "rename",
                    "filepath_fields": ["from", "to"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let extension_path = isolated.path().join("git-ai.mts");
    fs::write(
        &extension_path,
        include_str!("../../agent-support/pi/git-ai.ts"),
    )
    .unwrap();

    let (_session_dir, session_path) = copy_fixture_to_temp("pi-session-simple.jsonl");
    let output = std::process::Command::new("node")
        .arg("--experimental-strip-types")
        .arg(fixture_path("pi-hashline-parser.test.mjs"))
        .arg(&extension_path)
        .arg(isolated.path())
        .arg(&session_path)
        .env("HOME", isolated.path())
        .env("USERPROFILE", isolated.path())
        .output()
        .expect("Pi extension tests require Node.js 22.6 or newer");
    assert!(
        output.status.success(),
        "Pi parser cases failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_pi_extension_tracks_hashline_edits_and_isolates_non_git_paths() {
    let repo = TestRepo::new();
    let root = repo.canonical_path();
    let names = [
        "legacy.txt",
        "raw.txt",
        "empty.txt",
        "first.txt",
        "config##hostname.home",
        "move source.txt",
        "overwrite src.txt",
        "overwrite dst.txt",
        "lead-space src.txt",
        " lead-space dst.txt",
        "labeled.txt",
        "colon-prefix.txt",
        "underscore-a.txt",
        "underscore-b.txt",
        "localhost-src.txt",
        "localhost/dst.txt",
        "cut-src.txt",
        "unrelated.txt",
        "ignored.txt",
    ];
    for name in names {
        let path = root.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, "// baseline\n").unwrap();
    }
    repo.stage_all_and_commit("Initial Pi extension files")
        .unwrap();
    for name in names {
        repo.filename(name)
            .assert_committed_lines(crate::lines!["// baseline".unattributed_human()]);
    }

    let other_repo = TestRepo::new();
    for other_name in ["other.txt", "paste-dst.txt"] {
        fs::write(other_repo.path().join(other_name), "// baseline\n").unwrap();
    }
    other_repo
        .stage_all_and_commit("Other repository baseline")
        .unwrap();
    for other_name in ["other.txt", "paste-dst.txt"] {
        other_repo
            .filename(other_name)
            .assert_committed_lines(crate::lines!["// baseline".unattributed_human()]);
    }

    let isolated = tempdir_outside_git();
    let session_path = isolated.path().join("pi-session-simple.jsonl");
    fs::copy(fixture_path("pi-session-simple.jsonl"), &session_path).unwrap();
    let outside_path = isolated.path().join("outside.txt");
    fs::write(&outside_path, "// baseline\n").unwrap();

    // Uncommitted human additions before the multi-file hashline patch.
    fs::write(root.join("first.txt"), "// baseline\n// manual first\n").unwrap();
    fs::write(
        root.join("move source.txt"),
        "// baseline\n// manual moved\n",
    )
    .unwrap();
    fs::write(
        root.join("overwrite src.txt"),
        "// baseline\n// manual overwrite\n",
    )
    .unwrap();
    fs::write(
        root.join("lead-space src.txt"),
        "// baseline\n// manual lead-space\n",
    )
    .unwrap();
    fs::write(
        root.join("localhost-src.txt"),
        "// baseline\n// manual localhost move\n",
    )
    .unwrap();
    fs::write(root.join("cut-src.txt"), "// baseline\n// manual cut\n").unwrap();
    repo.git_ai(&[
        "checkpoint",
        "mock_known_human",
        "first.txt",
        "overwrite src.txt",
        "lead-space src.txt",
        "localhost-src.txt",
        "cut-src.txt",
    ])
    .unwrap();

    let command_env = repo.git_ai_command_without_pre_sync_for_test(&[], &[]);
    let binary_path = command_env.get_program();
    let extension_path = isolated.path().join("git-ai.mts");
    fs::write(
        &extension_path,
        git_ai::mdm::agents::PiInstaller::generate_extension_content(Path::new(binary_path)),
    )
    .unwrap();

    let mut command = std::process::Command::new("node");
    for (key, value) in command_env.get_envs() {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }
    let output = command
        .arg("--experimental-strip-types")
        .arg(fixture_path("pi-extension-harness.mjs"))
        .arg(&extension_path)
        .arg(&root)
        .arg(&session_path)
        .arg(&outside_path)
        .arg(other_repo.canonical_path())
        .current_dir(isolated.path())
        .output()
        .expect("Pi extension tests require Node.js 22.6 or newer");
    assert!(
        output.status.success(),
        "Pi extension harness failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    repo.sync_daemon_force();
    // Deterministically drain other_repo's family on repo's daemon (which received
    // the cross-repo batch) before committing in other_repo.
    let other_root = other_repo.canonical_path();
    let sync_response = git_ai::daemon::send_control_request(
        &repo.daemon_control_socket_path(),
        &git_ai::daemon::control_api::ControlRequest::SyncFamily {
            repo_working_dir: other_root.to_string_lossy().to_string(),
        },
    )
    .expect("SyncFamily for other_repo should succeed");
    assert!(
        sync_response.ok,
        "SyncFamily for other_repo failed: {:?}",
        sync_response.error
    );
    repo.git_ai(&["checkpoint", "mock_known_human", "first.txt"])
        .unwrap();

    repo.stage_all_and_commit("Hashline extension edits")
        .unwrap();
    repo.filename("legacy.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// legacy AI".ai(),
        ]);
    repo.filename("raw.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// raw AI".ai(),
        ]);
    repo.filename("first.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// manual first".human(),
            "// AI first".ai(),
            "[unrelated.txt#CAFE]".ai(),
            "MV unrelated.txt".ai(),
            "  *** End Patch".ai(),
            "// manual after".human(),
        ]);
    repo.filename("config##hostname.home")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// AI config".ai(),
        ]);
    repo.filename("renamed file.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// manual moved".unattributed_human(),
        ]);
    repo.filename("overwrite dst.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// manual overwrite".unattributed_human(),
        ]);
    repo.filename(" lead-space dst.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// manual lead-space".unattributed_human(),
        ]);
    repo.filename("labeled.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// AI labeled".ai(),
        ]);
    repo.filename("colon-prefix.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// AI colon-prefix".ai(),
        ]);
    repo.filename("underscore-a.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// AI under a".ai(),
        ]);
    repo.filename("underscore-b.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// AI under b".ai(),
        ]);
    repo.filename("localhost/dst.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// manual localhost move".unattributed_human(),
        ]);
    repo.filename("cut-src.txt")
        .assert_committed_lines(crate::lines!["// baseline".unattributed_human()]);
    for unchanged in ["empty.txt", "unrelated.txt", "ignored.txt"] {
        let manual = format!("// manual {}", unchanged.strip_suffix(".txt").unwrap());
        repo.filename(unchanged)
            .assert_committed_lines(crate::lines![
                "// baseline".unattributed_human(),
                manual.unattributed_human(),
            ]);
    }
    for removed in [
        "move source.txt",
        "overwrite src.txt",
        "lead-space src.txt",
        "localhost-src.txt",
    ] {
        assert!(
            repo.git(&["ls-tree", "HEAD", "--", removed])
                .unwrap()
                .trim()
                .is_empty(),
            "{removed} should be absent from HEAD"
        );
    }
    assert_eq!(
        fs::read_to_string(&outside_path).unwrap(),
        "// baseline\n// outside edit\n"
    );

    other_repo
        .stage_all_and_commit("Cross-repository batch edit")
        .unwrap();
    other_repo
        .filename("other.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// AI other".ai(),
        ]);
    other_repo
        .filename("paste-dst.txt")
        .assert_committed_lines(crate::lines![
            "// baseline".unattributed_human(),
            "// manual cut".unattributed_human(),
        ]);
}

#[test]
fn test_pi_human_author_name_fragments_are_not_ai() {
    for name in [
        "Spike",
        "Pia",
        "Pi\u{0301}a",
        "Pi\u{FE0F}a",
        "Piper",
        "Wei Pi",
        "Campbell",
    ] {
        let mut repo = TestRepo::new();
        repo.patch_git_ai_config(|patch| {
            patch.author = Some(
                serde_json::from_value(json!({
                    "name": name,
                    "email": "human@example.invalid",
                }))
                .unwrap(),
            );
        });
        fs::write(repo.path().join("human.txt"), "Manual content\n").unwrap();
        repo.stage_all_and_commit_with_env(
            "Human author name",
            &[("GIT_AUTHOR_NAME", name), ("GIT_COMMITTER_NAME", name)],
        )
        .unwrap();
        let blame = repo.git_ai(&["blame", "human.txt"]).unwrap();
        assert!(
            blame.contains(name),
            "expected blame output to contain human author {name:?}, got:\n{blame}"
        );
        repo.filename("human.txt")
            .assert_committed_lines(crate::lines!["Manual content".human()]);
    }
}
