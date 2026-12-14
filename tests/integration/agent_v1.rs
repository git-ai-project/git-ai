use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use git_ai::commands::checkpoint_agent::presets::{ParsedHookEvent, resolve_preset};
use serde_json::json;
use std::fs;
use std::path::PathBuf;

fn parse_agent_v1(hook_input: &str) -> Result<Vec<ParsedHookEvent>, git_ai::error::GitAiError> {
    resolve_preset("agent-v1")?.parse(hook_input, "t_test")
}

#[test]
fn test_agent_v1_human_checkpoint_with_dirty_files() {
    let hook_input = json!({
        "type": "human",
        "repo_working_dir": "/Users/test/project",
        "will_edit_filepaths": ["/Users/test/project/file.ts"],
        "dirty_files": {
            "/Users/test/project/file.ts": "console.log('hello');"
        }
    })
    .to_string();

    let events = parse_agent_v1(&hook_input).unwrap();
    assert_eq!(events.len(), 1);
    match &events[0] {
        ParsedHookEvent::PreFileEdit(e) => {
            assert_eq!(e.context.agent_id.tool, "human");
            assert_eq!(e.context.agent_id.id, "human");
            assert_eq!(e.context.agent_id.model, "human");
            assert_eq!(e.context.cwd, PathBuf::from("/Users/test/project"));
            assert_eq!(
                e.file_paths,
                vec![PathBuf::from("/Users/test/project/file.ts")]
            );
            let dirty_files = e.dirty_files.as_ref().unwrap();
            assert_eq!(dirty_files.len(), 1);
            assert_eq!(
                dirty_files
                    .get(&PathBuf::from("/Users/test/project/file.ts"))
                    .unwrap(),
                "console.log('hello');"
            );
        }
        _ => panic!("Expected PreFileEdit for human checkpoint"),
    }
}

#[test]
fn test_agent_v1_ai_agent_checkpoint_with_dirty_files() {
    let hook_input = json!({
        "type": "ai_agent",
        "repo_working_dir": "/Users/test/project",
        "edited_filepaths": ["/Users/test/project/file.ts"],
        "transcript": {"messages": []},
        "agent_name": "test-agent",
        "model": "test-model",
        "conversation_id": "test-123",
        "dirty_files": {
            "/Users/test/project/file.ts": "console.log('hello');"
        }
    })
    .to_string();

    let events = parse_agent_v1(&hook_input).unwrap();
    assert_eq!(events.len(), 1);
    match &events[0] {
        ParsedHookEvent::PostFileEdit(e) => {
            assert_eq!(e.context.agent_id.tool, "test-agent");
            assert_eq!(e.context.agent_id.id, "test-123");
            assert_eq!(e.context.agent_id.model, "test-model");
            assert_eq!(e.context.cwd, PathBuf::from("/Users/test/project"));
            assert_eq!(
                e.file_paths,
                vec![PathBuf::from("/Users/test/project/file.ts")]
            );
            let dirty_files = e.dirty_files.as_ref().unwrap();
            assert_eq!(dirty_files.len(), 1);
            assert_eq!(
                dirty_files
                    .get(&PathBuf::from("/Users/test/project/file.ts"))
                    .unwrap(),
                "console.log('hello');"
            );
            // Inline transcripts removed - should now be None
            assert!(e.stream_source.is_none());
        }
        _ => panic!("Expected PostFileEdit for ai_agent checkpoint"),
    }
}

#[test]
fn test_agent_v1_human_checkpoint_without_dirty_files() {
    let hook_input = json!({
        "type": "human",
        "repo_working_dir": "/Users/test/project",
        "will_edit_filepaths": ["/Users/test/project/file.ts"]
    })
    .to_string();

    let events = parse_agent_v1(&hook_input).unwrap();
    assert_eq!(events.len(), 1);
    match &events[0] {
        ParsedHookEvent::PreFileEdit(e) => {
            assert!(e.dirty_files.is_none());
            assert_eq!(
                e.file_paths,
                vec![PathBuf::from("/Users/test/project/file.ts")]
            );
        }
        _ => panic!("Expected PreFileEdit"),
    }
}

#[test]
fn test_agent_v1_ai_agent_checkpoint_without_dirty_files() {
    let hook_input = json!({
        "type": "ai_agent",
        "repo_working_dir": "/Users/test/project",
        "edited_filepaths": ["/Users/test/project/file.ts"],
        "transcript": {"messages": []},
        "agent_name": "test-agent",
        "model": "test-model",
        "conversation_id": "test-123"
    })
    .to_string();

    let events = parse_agent_v1(&hook_input).unwrap();
    assert_eq!(events.len(), 1);
    match &events[0] {
        ParsedHookEvent::PostFileEdit(e) => {
            assert!(e.dirty_files.is_none());
            assert_eq!(
                e.file_paths,
                vec![PathBuf::from("/Users/test/project/file.ts")]
            );
            assert_eq!(e.context.agent_id.tool, "test-agent");
            assert_eq!(e.context.agent_id.id, "test-123");
            assert_eq!(e.context.agent_id.model, "test-model");
        }
        _ => panic!("Expected PostFileEdit"),
    }
}

#[test]
fn test_agent_v1_dirty_files_multiple_files() {
    let hook_input = json!({
        "type": "ai_agent",
        "repo_working_dir": "/Users/test/project",
        "edited_filepaths": ["/Users/test/project/file1.ts", "/Users/test/project/file2.ts"],
        "transcript": {"messages": []},
        "agent_name": "test-agent",
        "model": "test-model",
        "conversation_id": "test-123",
        "dirty_files": {
            "/Users/test/project/file1.ts": "content1",
            "/Users/test/project/file2.ts": "content2"
        }
    })
    .to_string();

    let events = parse_agent_v1(&hook_input).unwrap();
    assert_eq!(events.len(), 1);
    match &events[0] {
        ParsedHookEvent::PostFileEdit(e) => {
            let dirty_files = e.dirty_files.as_ref().unwrap();
            assert_eq!(dirty_files.len(), 2);
            assert_eq!(
                dirty_files
                    .get(&PathBuf::from("/Users/test/project/file1.ts"))
                    .unwrap(),
                "content1"
            );
            assert_eq!(
                dirty_files
                    .get(&PathBuf::from("/Users/test/project/file2.ts"))
                    .unwrap(),
                "content2"
            );
            assert_eq!(e.file_paths.len(), 2);
        }
        _ => panic!("Expected PostFileEdit"),
    }
}

#[test]
fn test_agent_v1_dirty_files_relative_paths_resolved_to_absolute() {
    let hook_input = json!({
        "type": "human",
        "repo_working_dir": "/Users/test/project",
        "will_edit_filepaths": ["src/main.rs"],
        "dirty_files": {
            "src/main.rs": "fn main() {}"
        }
    })
    .to_string();

    let events = parse_agent_v1(&hook_input).unwrap();
    match &events[0] {
        ParsedHookEvent::PreFileEdit(e) => {
            assert_eq!(
                e.file_paths,
                vec![PathBuf::from("/Users/test/project/src/main.rs")]
            );
            let dirty_files = e.dirty_files.as_ref().unwrap();
            assert!(
                dirty_files.contains_key(&PathBuf::from("/Users/test/project/src/main.rs")),
                "dirty_files keys should be resolved to absolute paths"
            );
        }
        _ => panic!("Expected PreFileEdit"),
    }

    let hook_input = json!({
        "type": "ai_agent",
        "repo_working_dir": "/Users/test/project",
        "edited_filepaths": ["src/main.rs"],
        "agent_name": "github-copilot-jetbrains",
        "model": "unknown",
        "conversation_id": "session-1",
        "dirty_files": {
            "src/main.rs": "fn main() { println!(\"hello\"); }"
        }
    })
    .to_string();

    let events = parse_agent_v1(&hook_input).unwrap();
    match &events[0] {
        ParsedHookEvent::PostFileEdit(e) => {
            assert_eq!(
                e.file_paths,
                vec![PathBuf::from("/Users/test/project/src/main.rs")]
            );
            let dirty_files = e.dirty_files.as_ref().unwrap();
            assert!(
                dirty_files.contains_key(&PathBuf::from("/Users/test/project/src/main.rs")),
                "dirty_files keys should be resolved to absolute paths"
            );
        }
        _ => panic!("Expected PostFileEdit"),
    }
}

#[test]
fn test_agent_v1_relative_dirty_files_e2e_attribution() {
    let repo = TestRepo::new();
    let file_path = repo.path().join("test.txt");

    fs::write(&file_path, "original line\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("test.txt");
    file.assert_committed_lines(crate::lines!["original line".unattributed_human(),]);

    let repo_dir = repo.path().to_string_lossy().to_string();

    let pre_edit_content = "original line\n";
    let human_payload = json!({
        "type": "human",
        "repo_working_dir": repo_dir,
        "will_edit_filepaths": ["test.txt"],
        "dirty_files": {
            "test.txt": pre_edit_content
        }
    })
    .to_string();
    repo.git_ai(&["checkpoint", "agent-v1", "--hook-input", &human_payload])
        .unwrap();

    let post_edit_content = "original line\nAI added line\n";
    fs::write(&file_path, post_edit_content).unwrap();

    let ai_payload = json!({
        "type": "ai_agent",
        "repo_working_dir": repo_dir,
        "edited_filepaths": ["test.txt"],
        "agent_name": "github-copilot-jetbrains",
        "model": "unknown",
        "conversation_id": "session-123",
        "dirty_files": {
            "test.txt": post_edit_content
        }
    })
    .to_string();
    repo.git_ai(&["checkpoint", "agent-v1", "--hook-input", &ai_payload])
        .unwrap();

    repo.stage_all_and_commit("AI edit").unwrap();
    file.assert_committed_lines(crate::lines![
        "original line".unattributed_human(),
        "AI added line".ai(),
    ]);
}

#[test]
fn test_agent_v1_reclaims_same_content_from_known_human_without_pre_edit() {
    let repo = TestRepo::new();
    let mut file = repo.filename("f");
    fs::write(repo.path().join("f"), "base\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    file.assert_committed_lines(crate::lines!["base".unattributed_human()]);

    let content = "base\nagent line\n";
    fs::write(repo.path().join("f"), content).unwrap();
    let payload = json!({
        "cwd": repo.path(),
        "edited_filepaths": ["f"],
        "dirty_files": {"f": content},
    })
    .to_string();
    repo.git_ai(&["checkpoint", "known_human", "--hook-input", &payload])
        .unwrap();
    checkpoint_agent_v1_fixture(&repo, "f", content);

    repo.stage_all_and_commit("result").unwrap();
    repo.git_ai(&["await"]).unwrap();
    let raw_stats = repo.git_ai(&["stats", "HEAD", "--json"]).unwrap();
    println!("{raw_stats}");
    file.assert_committed_lines(crate::lines![
        "base".unattributed_human(),
        "agent line".ai(),
    ]);
    let stats: serde_json::Value = serde_json::from_str(&raw_stats).unwrap();
    assert_eq!(stats["human_additions"], 0);
    assert_eq!(stats["ai_additions"], 1);
    assert_eq!(
        stats["tool_model_breakdown"]["codebuddy::fixture"]["ai_additions"],
        1
    );
}

fn checkpoint_agent_v1_fixture(repo: &TestRepo, file: &str, content: &str) {
    let payload = json!({
        "type": "ai_agent",
        "repo_working_dir": repo.path(),
        "edited_filepaths": [file],
        "agent_name": "codebuddy",
        "model": "fixture",
        "conversation_id": "same-content-race",
        "dirty_files": {file: content},
    })
    .to_string();
    repo.git_ai(&["checkpoint", "agent-v1", "--hook-input", &payload])
        .unwrap();
}

#[test]
fn test_agent_v1_same_content_race_preserves_earlier_known_human_edit() {
    let repo = TestRepo::new();
    let mut file = repo.filename("f");
    let path = repo.path().join("f");
    fs::write(&path, "base\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    file.assert_committed_lines(crate::lines!["base".unattributed_human()]);

    fs::write(&path, "human line\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "f"])
        .unwrap();
    let content = "human line\nagent line\n";
    fs::write(&path, content).unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "f"])
        .unwrap();
    checkpoint_agent_v1_fixture(&repo, "f", content);

    repo.stage_all_and_commit("Human and agent edits").unwrap();
    file.assert_committed_lines(crate::lines!["human line".human(), "agent line".ai(),]);
    let raw_stats = repo.git_ai(&["stats", "HEAD", "--json"]).unwrap();
    let stats: serde_json::Value = serde_json::from_str(&raw_stats).unwrap();
    assert_eq!(stats["human_additions"], 1);
    assert_eq!(stats["ai_additions"], 1);
}

#[test]
fn test_agent_v1_same_content_race_leaves_an_old_known_human_edit_alone() {
    let repo = TestRepo::new();
    let mut file = repo.filename("f");
    let path = repo.path().join("f");
    fs::write(&path, "base\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    file.assert_committed_lines(crate::lines!["base".unattributed_human()]);

    let content = "base\nhuman line\n";
    fs::write(&path, content).unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "f"])
        .unwrap();
    repo.git_ai(&["await"]).unwrap();
    let working_log = repo.current_working_logs();
    let mut checkpoints = working_log.read_all_checkpoints().unwrap();
    assert_eq!(checkpoints.len(), 1);
    checkpoints[0].timestamp -= 60;
    working_log.write_all_checkpoints(&checkpoints).unwrap();
    checkpoint_agent_v1_fixture(&repo, "f", content);

    repo.stage_all_and_commit("Human edit").unwrap();
    file.assert_committed_lines(crate::lines![
        "base".unattributed_human(),
        "human line".human(),
    ]);
}

#[test]
fn test_unscoped_mock_ai_does_not_reclaim_a_known_human_edit() {
    let repo = TestRepo::new();
    let mut human_file = repo.filename("human.txt");
    let mut agent_file = repo.filename("agent.txt");
    let human_path = repo.path().join("human.txt");
    let agent_path = repo.path().join("agent.txt");
    fs::write(&human_path, "base\n").unwrap();
    fs::write(&agent_path, "base\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    human_file.assert_committed_lines(crate::lines!["base".unattributed_human()]);
    agent_file.assert_committed_lines(crate::lines!["base".unattributed_human()]);

    fs::write(&human_path, "base\nhuman line\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "human.txt"])
        .unwrap();
    fs::write(&agent_path, "base\nagent line\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_ai"]).unwrap();

    repo.stage_all_and_commit("Human and agent edits").unwrap();
    human_file.assert_committed_lines(crate::lines![
        "base".unattributed_human(),
        "human line".human(),
    ]);
    agent_file.assert_committed_lines(crate::lines![
        "base".unattributed_human(),
        "agent line".ai(),
    ]);
}

#[test]
fn test_agent_v1_shell_command_e2e_attribution() {
    let repo = TestRepo::new();
    let file_path = repo.path().join("script-output.txt");

    fs::write(&file_path, "base line\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("script-output.txt");
    file.assert_committed_lines(crate::lines!["base line".unattributed_human(),]);

    let repo_dir = repo.canonical_path().to_string_lossy().to_string();

    let pre_payload = json!({
        "type": "pre_shell_command",
        "repo_working_dir": repo_dir,
        "agent_name": "agent-v1-test",
        "model": "test-model",
        "conversation_id": "shell-session-123",
        "tool_use_id": "shell-tool-1",
        "command": "printf 'created by shell\\n' >> script-output.txt"
    })
    .to_string();
    repo.git_ai(&["checkpoint", "agent-v1", "--hook-input", &pre_payload])
        .unwrap();

    fs::write(&file_path, "base line\ncreated by shell\n").unwrap();

    let post_payload = json!({
        "type": "post_shell_command",
        "repo_working_dir": repo_dir,
        "agent_name": "agent-v1-test",
        "model": "test-model",
        "conversation_id": "shell-session-123",
        "tool_use_id": "shell-tool-1",
        "command": "printf 'created by shell\\n' >> script-output.txt"
    })
    .to_string();
    repo.git_ai(&["checkpoint", "agent-v1", "--hook-input", &post_payload])
        .unwrap();

    repo.stage_all_and_commit("Agent v1 shell edit").unwrap();
    file.assert_committed_lines(crate::lines![
        "base line".unattributed_human(),
        "created by shell".ai(),
    ]);
}
