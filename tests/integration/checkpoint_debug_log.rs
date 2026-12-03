use crate::repos::test_repo::TestRepo;

#[test]
fn test_checkpoint_debug_log_writes_when_enabled() {
    let mut repo = TestRepo::new();
    repo.patch_git_ai_config(|patch| {
        patch.feature_flags = Some(serde_json::json!({"checkpoint_debug_log": true}));
    });

    let file_path = repo.path().join("test.txt");
    std::fs::write(&file_path, "hello\n").unwrap();

    repo.git_ai(&["checkpoint", "mock_known_human", "test.txt"])
        .unwrap();

    let log_dir = repo
        .test_home_path()
        .join(".git-ai")
        .join("internal")
        .join("checkpoint-debug-logs");
    assert!(log_dir.exists(), "checkpoint-debug-logs dir should exist");

    let entries: Vec<_> = std::fs::read_dir(&log_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(entries.len(), 1, "should have exactly one daily log file");

    let content = std::fs::read_to_string(entries[0].path()).unwrap();
    let line: serde_json::Value = serde_json::from_str(content.trim()).unwrap();
    assert_eq!(line["preset_name"], "mock_known_human");
    assert!(line["trace_id"].is_string());
    assert!(line["timestamp"].is_string());
    assert!(line["event_count"].is_number());
    assert!(line["requests"].is_array());
}

#[test]
fn test_checkpoint_debug_log_does_not_write_when_disabled() {
    let repo = TestRepo::new();

    let file_path = repo.path().join("test.txt");
    std::fs::write(&file_path, "hello\n").unwrap();

    repo.git_ai(&["checkpoint", "mock_known_human", "test.txt"])
        .unwrap();

    let log_dir = repo
        .test_home_path()
        .join(".git-ai")
        .join("internal")
        .join("checkpoint-debug-logs");
    assert!(
        !log_dir.exists(),
        "checkpoint-debug-logs dir should NOT exist when flag is off"
    );
}

#[test]
fn test_checkpoint_debug_log_appends_multiple_entries() {
    let mut repo = TestRepo::new();
    repo.patch_git_ai_config(|patch| {
        patch.feature_flags = Some(serde_json::json!({"checkpoint_debug_log": true}));
    });

    let file_path = repo.path().join("test.txt");
    std::fs::write(&file_path, "hello\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "test.txt"])
        .unwrap();

    std::fs::write(&file_path, "hello\nworld\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "test.txt"]).unwrap();

    let log_dir = repo
        .test_home_path()
        .join(".git-ai")
        .join("internal")
        .join("checkpoint-debug-logs");

    let entries: Vec<_> = std::fs::read_dir(&log_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(entries.len(), 1);

    let content = std::fs::read_to_string(entries[0].path()).unwrap();
    let lines: Vec<&str> = content.trim().lines().collect();
    assert_eq!(lines.len(), 2, "should have two JSONL entries");

    let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(first["preset_name"], "mock_known_human");
    assert_eq!(second["preset_name"], "mock_ai");
}

/// Task13c W36: a hook the preset rejects is exactly the one to diagnose, so it
/// is logged too, but as its event and key names only: no payload values and
/// no error text (which can quote values such as the tool name).
#[test]
fn test_checkpoint_debug_log_records_rejected_hook_keys_only() {
    let mut repo = TestRepo::new();
    repo.patch_git_ai_config(|patch| {
        patch.feature_flags = Some(serde_json::json!({"checkpoint_debug_log": true}));
    });

    let hook = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "session_id": "SENTINEL_SESSION_VALUE",
        "cwd": repo.path(),
        "tool_name": "SENTINEL_TOOL_VALUE",
    })
    .to_string();
    let _ = repo.git_ai(&["checkpoint", "codex", "--hook-input", &hook]);

    let log_dir = repo
        .test_home_path()
        .join(".git-ai")
        .join("internal")
        .join("checkpoint-debug-logs");
    let entries: Vec<_> = std::fs::read_dir(&log_dir)
        .expect("rejected hook should still be logged")
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(entries.len(), 1);
    let content = std::fs::read_to_string(entries[0].path()).unwrap();
    assert!(
        !content.contains("SENTINEL"),
        "payload value logged: {content}"
    );
    assert!(!content.contains(&repo.path().display().to_string()));
    let line: serde_json::Value = serde_json::from_str(content.trim()).unwrap();
    assert_eq!(line["preset_name"], "codex");
    assert_eq!(line["rejected"], true);
    assert_eq!(line["hook_event_name"], "PreToolUse");
    assert_eq!(
        line["hook_input_keys"],
        serde_json::json!(["cwd", "hook_event_name", "session_id", "tool_name"])
    );
    assert!(line.get("hook_input").is_none());
    assert!(line.get("error").is_none());
}
