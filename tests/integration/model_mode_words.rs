//! Task13e B1, lead rule R-M1: `auto`, `default`, `headless` and an empty model say
//! that the agent named no model. They are recorded as `unknown` for every preset.

use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use serde_json::json;
use std::fs;

fn recorded_model(preset: &str, model: &str) -> String {
    let repo = TestRepo::new();
    let file = repo.canonical_path().join("a.txt");
    let root = repo.canonical_path();
    for (claude_event, cursor_event) in
        [("PreToolUse", "preToolUse"), ("PostToolUse", "postToolUse")]
    {
        if claude_event == "PostToolUse" {
            fs::write(&file, "alpha\n").unwrap();
        }
        let input = match preset {
            "cursor" => json!({
                "conversation_id": "conv", "workspace_roots": [root],
                "hook_event_name": cursor_event, "tool_name": "Write", "model": model,
                "tool_input": {"file_path": file},
            }),
            "continue-cli" => json!({
                "session_id": "conv", "cwd": root, "transcript_path": "/nowhere/t.json",
                "hook_event_name": claude_event, "tool_name": "edit", "model": model,
                "tool_use_id": "edit-1", "tool_input": {"file_path": file},
            }),
            other => panic!("{other}"),
        };
        repo.git_ai(&["checkpoint", preset, "--hook-input", &input.to_string()])
            .unwrap();
    }
    let commit = repo.stage_all_and_commit("Edit").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(crate::lines!["alpha".ai()]);
    let sessions = &commit.authorship_log.metadata.sessions;
    sessions.values().next().unwrap().agent_id.model.clone()
}

#[test]
fn test_mode_words_are_recorded_as_unknown() {
    for preset in ["cursor", "continue-cli"] {
        for word in ["auto", "default", "headless", ""] {
            assert_eq!(recorded_model(preset, word), "unknown", "{preset} {word:?}");
        }
        assert_eq!(recorded_model(preset, "auto-1"), "auto-1", "{preset}");
    }
}
