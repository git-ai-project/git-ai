use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use crate::test_utils::fixture_path;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn assert_antigravity_hook_stdout(
    label: &str,
    repo: &TestRepo,
    extra_args: &[&str],
    stdin_payload: &str,
    expected: Value,
) {
    let mut args = vec!["checkpoint", "antigravity", "--hook-input", "stdin"];
    args.extend_from_slice(extra_args);
    let (stdout, stderr) = repo
        .git_ai_with_stdin_and_env_raw(&args, stdin_payload.as_bytes(), &[])
        .unwrap_or_else(|e| panic!("{label}: expected exit 0, got error: {e}"));
    let parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!(
            "{label}: stdout must be a single valid JSON value, got stdout={:?} stderr={:?}: {}",
            stdout, stderr, e
        )
    });
    assert_eq!(parsed, expected, "{label}: unexpected hook JSON response");
}

#[allow(clippy::too_many_arguments)]
fn run_edit_file_hooks(
    label: &str,
    repo: &TestRepo,
    cwd: &str,
    conv_id: &str,
    model_name: &str,
    transcript_path: Option<&str>,
    target_path_str: &str,
    write_path: &Path,
    new_content: &str,
) {
    let make = |event: &str| {
        let mut payload = json!({
            "hookEventName": event,
            "cwd": cwd,
            "workspacePaths": [cwd],
            "conversationId": conv_id,
            "modelName": model_name,
            "toolCall": {
                "id": "toolu_edit_1",
                "name": "edit_file",
                "args": {"Path": target_path_str}
            }
        });
        if let Some(tp) = transcript_path {
            payload["transcriptPath"] = json!(tp);
        }
        payload.to_string()
    };

    assert_antigravity_hook_stdout(
        &format!("{label} PreToolUse"),
        repo,
        &["--hook-event", "PreToolUse"],
        &make("PreToolUse"),
        json!({"decision": "allow"}),
    );
    fs::write(write_path, new_content).unwrap();
    assert_antigravity_hook_stdout(
        &format!("{label} PostToolUse"),
        repo,
        &["--hook-event", "PostToolUse"],
        &make("PostToolUse"),
        json!({}),
    );
}

#[test]
fn test_antigravity_cli_stdout_contract_fail_open() {
    let repo = TestRepo::new();
    let scratch_dir = TempDir::new().unwrap();
    let scratch_str = scratch_dir.path().to_string_lossy().to_string();
    let missing_file = scratch_dir
        .path()
        .join("nonexistent")
        .join("a.rs")
        .to_string_lossy()
        .to_string();

    let payload = |event: &str, tool: &str| {
        json!({
            "hookEventName": event,
            "cwd": scratch_str,
            "conversationId": "conv-stdout-1",
            "modelName": "gemini-3.6-flash-medium",
            "toolCall": {"id": "toolu_1", "name": tool, "args": {"Path": missing_file}}
        })
        .to_string()
    };

    assert_antigravity_hook_stdout(
        "PreToolUse read_file skip",
        &repo,
        &[],
        &payload("PreToolUse", "read_file"),
        json!({"decision": "allow"}),
    );
    assert_antigravity_hook_stdout(
        "PreToolUse non-git fail-open",
        &repo,
        &["--hook-event", "PreToolUse"],
        &payload("PreToolUse", "write_file"),
        json!({"decision": "allow"}),
    );
    assert_antigravity_hook_stdout(
        "PostToolUse read_file skip",
        &repo,
        &["--hook-event", "PostToolUse"],
        &payload("PostToolUse", "read_file"),
        json!({}),
    );
    assert_antigravity_hook_stdout(
        "PreToolUse empty stdin",
        &repo,
        &["--hook-event", "PreToolUse"],
        "",
        json!({"decision": "allow"}),
    );
    assert_antigravity_hook_stdout(
        "PostToolUse empty stdin",
        &repo,
        &["--hook-event", "PostToolUse"],
        "",
        json!({}),
    );
}

#[test]
fn test_antigravity_e2e_file_edit_protects_untracked_human_lines_and_reports_stats() {
    let repo = TestRepo::new();
    let fixture_str = fixture_path("antigravity-session-simple.jsonl")
        .to_string_lossy()
        .to_string();
    let cwd = repo.canonical_path().to_string_lossy().to_string();
    let file_path = repo.path().join("index.ts");

    fs::write(&file_path, "const header = 0;\nconst footer = 1;\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("index.ts");
    file.assert_committed_lines(crate::lines![
        "const header = 0;".unattributed_human(),
        "const footer = 1;".unattributed_human(),
    ]);

    // Uncheckpointed human edit before Antigravity's PreToolUse must stay human.
    fs::write(
        &file_path,
        "const header = 0;\nconst humanUntracked = 42;\nconst footer = 1;\n",
    )
    .unwrap();

    // `modelName: "auto"` exercises bounded transcript fallback end-to-end.
    run_edit_file_hooks(
        "e2e file",
        &repo,
        &cwd,
        "conv-e2e-file-1",
        "auto",
        Some(&fixture_str),
        &file_path.to_string_lossy(),
        &file_path,
        "const header = 0;\nconst humanUntracked = 42;\nconst footer = 1;\nexport function greet() {\n  return 'hi';\n}\n",
    );

    let status_output = repo.git_ai(&["status"]).unwrap();
    assert!(
        status_output.contains("antigravity"),
        "pre-commit status should mention antigravity, got:\n{}",
        status_output
    );

    let commit = repo.stage_all_and_commit("Antigravity edit").unwrap();
    let session = commit
        .authorship_log
        .metadata
        .sessions
        .values()
        .find(|s| s.agent_id.tool == "antigravity")
        .expect("committed authorship note should contain an antigravity session");
    assert_eq!(session.agent_id.id, "conv-e2e-file-1");
    assert_eq!(session.agent_id.model, "gemini-3.6-flash-medium");

    file.assert_committed_lines(crate::lines![
        "const header = 0;".unattributed_human(),
        "const humanUntracked = 42;".unattributed_human(),
        "const footer = 1;".unattributed_human(),
        "export function greet() {".ai(),
        "  return 'hi';".ai(),
        "}".ai(),
    ]);

    let stats: Value = serde_json::from_str(&repo.git_ai(&["stats", "--json"]).unwrap()).unwrap();
    assert_eq!(
        stats["tool_model_breakdown"]["antigravity::gemini-3.6-flash-medium"]["ai_accepted"]
            .as_u64(),
        Some(3)
    );
}

#[test]
fn test_antigravity_e2e_run_command_bash_attribution() {
    let repo = TestRepo::new();
    let cwd = repo.canonical_path().to_string_lossy().to_string();
    let conv_id = format!(
        "conv-e2e-bash-{}",
        repo.canonical_path()
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("repo")
    );

    fs::write(repo.path().join("README.md"), "# Seed\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    repo.filename("README.md")
        .assert_committed_lines(crate::lines!["# Seed".unattributed_human()]);

    let make = |event: &str| {
        json!({
            "hookEventName": event,
            "cwd": cwd,
            "workspacePaths": [cwd],
            "conversationId": conv_id,
            "modelName": "gemini-3.6-flash-medium",
            "toolCall": {
                "id": "toolu_cmd_1",
                "name": "run_command",
                "args": {
                    "CommandLine": "printf 'bash line 1\\nbash line 2\\n' > generated.txt",
                    "WaitMsBeforeAsync": 5000
                }
            }
        })
        .to_string()
    };

    assert_antigravity_hook_stdout(
        "e2e bash PreToolUse",
        &repo,
        &["--hook-event", "PreToolUse"],
        &make("PreToolUse"),
        json!({"decision": "allow"}),
    );
    fs::write(
        repo.path().join("generated.txt"),
        "bash line 1\nbash line 2\n",
    )
    .unwrap();
    assert_antigravity_hook_stdout(
        "e2e bash PostToolUse",
        &repo,
        &["--hook-event", "PostToolUse"],
        &make("PostToolUse"),
        json!({}),
    );

    let commit = repo.stage_all_and_commit("Antigravity bash edit").unwrap();
    assert!(!commit.authorship_log.attestations.is_empty());
    repo.filename("generated.txt")
        .assert_committed_lines(crate::lines!["bash line 1".ai(), "bash line 2".ai()]);
}

#[test]
fn test_antigravity_e2e_legacy_payload_without_event_cwd_or_tool_id() {
    let repo = TestRepo::new_dedicated_daemon();
    let ws = repo.canonical_path().to_string_lossy().to_string();
    let file_path = repo.path().join("legacy.rs");

    fs::write(&file_path, "fn top() {}\nfn bottom() {}\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("legacy.rs");
    file.assert_committed_lines(crate::lines![
        "fn top() {}".unattributed_human(),
        "fn bottom() {}".unattributed_human(),
    ]);

    fs::write(
        &file_path,
        "fn top() {}\nfn human_before_legacy_pre() {}\nfn bottom() {}\n",
    )
    .unwrap();

    // Pre-1.5.4 payload omitting `hookEventName`, `cwd`, and `toolCall.id`.
    let legacy_edit = json!({
        "workspacePaths": [ws],
        "conversationId": "conv-legacy-1",
        "modelName": "gemini-3.6-flash-medium",
        "toolCall": {"name": "edit_file", "args": {"Path": file_path.to_string_lossy()}}
    })
    .to_string();
    assert_antigravity_hook_stdout(
        "legacy edit PreToolUse",
        &repo,
        &["--hook-event", "PreToolUse"],
        &legacy_edit,
        json!({"decision": "allow"}),
    );
    fs::write(
        &file_path,
        "fn top() {}\nfn human_before_legacy_pre() {}\nfn bottom() {}\nfn from_legacy_agy() {}\n",
    )
    .unwrap();
    assert_antigravity_hook_stdout(
        "legacy edit PostToolUse",
        &repo,
        &["--hook-event", "PostToolUse"],
        &legacy_edit,
        json!({}),
    );

    // Recorded agy 1.0.x `write_to_file` + `TargetFile`.
    let legacy_write_path = repo.path().join("legacy_write.rs");
    let legacy_write = json!({
        "workspacePaths": [ws],
        "conversationId": "conv-legacy-1",
        "modelName": "gemini-3.6-flash-medium",
        "toolCall": {"name": "write_to_file", "args": {"TargetFile": legacy_write_path.to_string_lossy()}}
    })
    .to_string();
    assert_antigravity_hook_stdout(
        "legacy write_to_file PreToolUse",
        &repo,
        &["--hook-event", "PreToolUse"],
        &legacy_write,
        json!({"decision": "allow"}),
    );
    fs::write(&legacy_write_path, "fn from_legacy_write_to_file() {}\n").unwrap();
    assert_antigravity_hook_stdout(
        "legacy write_to_file PostToolUse",
        &repo,
        &["--hook-event", "PostToolUse"],
        &legacy_write,
        json!({}),
    );

    // `run_command` without `toolCall.id` fails open without claiming edits.
    let legacy_bash = json!({
        "workspacePaths": [ws],
        "conversationId": "conv-legacy-1",
        "modelName": "gemini-3.6-flash-medium",
        "toolCall": {"name": "run_command", "args": {"CommandLine": "echo hi > legacy_cmd.txt"}}
    })
    .to_string();
    assert_antigravity_hook_stdout(
        "legacy bash PreToolUse",
        &repo,
        &["--hook-event", "PreToolUse"],
        &legacy_bash,
        json!({"decision": "allow"}),
    );
    fs::write(repo.path().join("legacy_cmd.txt"), "hi\n").unwrap();
    assert_antigravity_hook_stdout(
        "legacy bash PostToolUse",
        &repo,
        &["--hook-event", "PostToolUse"],
        &legacy_bash,
        json!({}),
    );

    let commit = repo.stage_all_and_commit("Legacy agy edit").unwrap();
    assert!(!commit.authorship_log.attestations.is_empty());
    file.assert_committed_lines(crate::lines![
        "fn top() {}".unattributed_human(),
        "fn human_before_legacy_pre() {}".unattributed_human(),
        "fn bottom() {}".unattributed_human(),
        "fn from_legacy_agy() {}".ai(),
    ]);
    repo.filename("legacy_write.rs")
        .assert_committed_lines(crate::lines!["fn from_legacy_write_to_file() {}".ai()]);
    repo.filename("legacy_cmd.txt")
        .assert_committed_lines(crate::lines!["hi".unattributed_human()]);
}

#[test]
fn test_antigravity_e2e_subagent_worktree_under_app_data_dir_is_attributed() {
    let repo = TestRepo::new_dedicated_daemon();
    fs::write(repo.path().join("app.rs"), "fn init() {}\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    repo.filename("app.rs")
        .assert_committed_lines(crate::lines!["fn init() {}".unattributed_human()]);

    let wt_dir = repo
        .daemon_home_path()
        .join(".gemini")
        .join("antigravity-cli")
        .join("worktrees")
        .join("conv-wt-1")
        .join("subagent-wt");
    fs::create_dir_all(wt_dir.parent().unwrap()).unwrap();
    let wt_str = wt_dir.to_string_lossy().to_string();
    repo.git(&["worktree", "add", "-b", "agy-subagent-wt", &wt_str])
        .unwrap();

    let wt_file = wt_dir.join("app.rs");
    let wt_cwd = wt_dir
        .canonicalize()
        .unwrap_or_else(|_| wt_dir.clone())
        .to_string_lossy()
        .to_string();
    let artifact_dir = repo
        .daemon_home_path()
        .join(".gemini")
        .join("antigravity-cli")
        .join("brain")
        .join("conv-wt-1")
        .to_string_lossy()
        .to_string();

    let make = |event: &str| {
        json!({
            "hookEventName": event,
            "cwd": wt_cwd,
            "workspacePaths": [wt_cwd],
            "conversationId": "conv-wt-1",
            "artifactDirectoryPath": artifact_dir,
            "modelName": "gemini-3.6-flash-medium",
            "toolCall": {"id": "toolu_wt_1", "name": "edit_file", "args": {"Path": wt_file.to_string_lossy()}}
        })
        .to_string()
    };
    assert_antigravity_hook_stdout(
        "subagent worktree PreToolUse",
        &repo,
        &["--hook-event", "PreToolUse"],
        &make("PreToolUse"),
        json!({"decision": "allow"}),
    );
    fs::write(&wt_file, "fn init() {}\nfn subagent_change() {}\n").unwrap();
    assert_antigravity_hook_stdout(
        "subagent worktree PostToolUse",
        &repo,
        &["--hook-event", "PostToolUse"],
        &make("PostToolUse"),
        json!({}),
    );

    repo.git(&["-C", &wt_str, "add", "-A"]).unwrap();
    repo.git(&["-C", &wt_str, "commit", "-m", "Subagent worktree edit"])
        .unwrap();

    let blame = repo
        .git_ai_from_working_dir(&wt_dir, &["blame", "app.rs"])
        .expect("git-ai blame in subagent worktree should succeed");
    let lines: Vec<&str> = blame.lines().collect();
    assert_eq!(lines.len(), 2, "unexpected blame output:\n{}", blame);
    assert!(lines[0].contains("fn init() {}") && !lines[0].contains("antigravity"));
    assert!(lines[1].contains("fn subagent_change() {}") && lines[1].contains("antigravity"));
}

#[test]
fn test_antigravity_e2e_repo_filters_file_uri_and_cjk_path() {
    // 1. Repository exclusions skip excluded repos while keeping attribution on allowed repos
    //    (including `file:///` URIs with percent-encoded spaces).
    let allowed_repo = TestRepo::new_dedicated_daemon();
    let excluded_repo = TestRepo::new_dedicated_daemon();
    allowed_repo
        .git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/org/allowed.git",
        ])
        .unwrap();
    excluded_repo
        .git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/org/secret.git",
        ])
        .unwrap();
    for repo in [&allowed_repo, &excluded_repo] {
        let cfg_path = repo.daemon_home_path().join(".git-ai").join("config.json");
        fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        fs::write(&cfg_path, r#"{"exclude_repositories":["*secret*"]}"#).unwrap();
    }

    let allowed_file = allowed_repo.path().join("my file.rs");
    fs::write(&allowed_file, "fn start() {}\n").unwrap();
    allowed_repo.stage_all_and_commit("Init allowed").unwrap();
    let mut allowed_tf = allowed_repo.filename("my file.rs");
    allowed_tf.assert_committed_lines(crate::lines!["fn start() {}".unattributed_human()]);

    let excluded_file = excluded_repo.path().join("secret.rs");
    fs::write(&excluded_file, "fn base() {}\n").unwrap();
    excluded_repo.stage_all_and_commit("Init excluded").unwrap();
    let mut excluded_tf = excluded_repo.filename("secret.rs");
    excluded_tf.assert_committed_lines(crate::lines!["fn base() {}".unattributed_human()]);

    let allowed_cwd = allowed_repo.canonical_path().to_string_lossy().to_string();
    let file_uri = url::Url::from_file_path(allowed_repo.canonical_path().join("my file.rs"))
        .unwrap()
        .to_string();
    assert!(file_uri.contains("%20"));
    run_edit_file_hooks(
        "allowed file URI",
        &allowed_repo,
        &allowed_cwd,
        "conv-allowed-1",
        "gemini-3.6-flash-medium",
        None,
        &file_uri,
        &allowed_file,
        "fn start() {}\nfn allowed_ai() {}\n",
    );

    let excluded_cwd = excluded_repo.canonical_path().to_string_lossy().to_string();
    run_edit_file_hooks(
        "excluded repo",
        &excluded_repo,
        &excluded_cwd,
        "conv-excluded-1",
        "gemini-3.6-flash-medium",
        None,
        &excluded_file.to_string_lossy(),
        &excluded_file,
        "fn base() {}\nfn secret_edit() {}\n",
    );

    allowed_repo.stage_all_and_commit("Allowed edit").unwrap();
    allowed_tf.assert_committed_lines(crate::lines![
        "fn start() {}".unattributed_human(),
        "fn allowed_ai() {}".ai(),
    ]);
    let excluded_commit = excluded_repo.stage_all_and_commit("Excluded edit").unwrap();
    assert!(excluded_commit.authorship_log.metadata.sessions.is_empty());
    excluded_tf.assert_committed_lines(crate::lines![
        "fn base() {}".unattributed_human(),
        "fn secret_edit() {}".human(),
    ]);

    // 2. Non-ASCII / Chinese paths (`中文项目/main.rs`) attribute cleanly without UTF-8 slicing panics.
    let cjk_repo = TestRepo::new_dedicated_daemon();
    let cjk_dir = cjk_repo.path().join("中文项目");
    fs::create_dir_all(&cjk_dir).unwrap();
    let cjk_file = cjk_dir.join("main.rs");
    fs::write(&cjk_file, "fn init() {}\n").unwrap();
    cjk_repo.stage_all_and_commit("Init CJK").unwrap();
    let mut cjk_tf = cjk_repo.filename("中文项目/main.rs");
    cjk_tf.assert_committed_lines(crate::lines!["fn init() {}".unattributed_human()]);

    let cjk_cwd = cjk_repo
        .canonical_path()
        .join("中文项目")
        .to_string_lossy()
        .to_string();
    run_edit_file_hooks(
        "CJK path",
        &cjk_repo,
        &cjk_cwd,
        "conv-cjk-1",
        "gemini-3.6-flash-medium",
        None,
        &cjk_file.to_string_lossy(),
        &cjk_file,
        "fn init() {}\nfn cjk_ai() {}\n",
    );
    cjk_repo.stage_all_and_commit("CJK AI edit").unwrap();
    cjk_tf.assert_committed_lines(crate::lines![
        "fn init() {}".unattributed_human(),
        "fn cjk_ai() {}".ai(),
    ]);
}

#[test]
fn test_antigravity_uninstall_hooks_cli_cleans_leftover_hooks_after_tool_removal() {
    let repo = TestRepo::new();
    let fake_home = TempDir::new().unwrap();
    let empty_path = TempDir::new().unwrap();
    let hooks_path = fake_home
        .path()
        .join(".gemini")
        .join("config")
        .join("hooks.json");
    fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();

    // Shared `~/.gemini/config/hooks.json` left behind after Antigravity binaries
    // and `~/.gemini/antigravity*` app-data directories were removed.
    let initial = json!({
        "custom-runner": {
            "PostToolUse": [{
                "matcher": "run_command",
                "hooks": [{"type": "command", "command": "./scripts/lint.sh"}]
            }]
        },
        "git-ai": {
            "PreToolUse": [{
                "matcher": "*",
                "hooks": [{"type": "command", "command": "/usr/local/bin/git-ai checkpoint antigravity --hook-input stdin --hook-event PreToolUse"}]
            }],
            "PostToolUse": [{
                "matcher": "*",
                "hooks": [{"type": "command", "command": "/usr/local/bin/git-ai checkpoint antigravity --hook-input stdin --hook-event PostToolUse"}]
            }]
        }
    });
    fs::write(&hooks_path, serde_json::to_string_pretty(&initial).unwrap()).unwrap();

    let home_str = fake_home.path().to_string_lossy().to_string();
    let empty_path_str = empty_path.path().to_string_lossy().to_string();
    let output = repo
        .git_ai_command_without_pre_sync_for_test(
            &["uninstall-hooks"],
            &[
                ("HOME", &home_str),
                ("USERPROFILE", &home_str),
                ("APPDATA", &home_str),
                ("LOCALAPPDATA", &home_str),
                ("XDG_CONFIG_HOME", &home_str),
                ("PATH", &empty_path_str),
            ],
        )
        .output()
        .expect("run git-ai uninstall-hooks");
    assert!(
        output.status.success(),
        "git-ai uninstall-hooks failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let after: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert!(
        after.get("git-ai").is_none(),
        "leftover git-ai Antigravity hooks should be removed by `git-ai uninstall-hooks`, got:\n{}",
        after
    );
    assert_eq!(after["custom-runner"], initial["custom-runner"]);
}

crate::reuse_tests_in_worktree!(
    test_antigravity_e2e_file_edit_protects_untracked_human_lines_and_reports_stats,
    test_antigravity_e2e_run_command_bash_attribution,
);
