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

/// Runs the plugin template under `python3`, as the OpenCode tests run theirs
/// under `node`, with `hermes-plugin-harness.py` in place of Hermes.
#[cfg(not(windows))]
mod plugin_cwd {
    use super::*;
    use crate::test_utils::fixture_path;
    use std::process::Command;

    const TASK_ID: &str = "task-1";
    /// What a gateway session binds as the session key. It differs from the
    /// task id, which is the id of the session.
    const SESSION_KEY: &str = "gateway-session-key";

    /// Hermes records the cwd under the task id, as the CLI does.
    fn set_base(dir: &Path) -> Value {
        set_base_under(TASK_ID, dir)
    }

    fn set_base_under(key: &str, dir: &Path) -> Value {
        json!({ "set_base": { "key": key, "dir": dir } })
    }

    fn write(path: &Path, content: &str) -> Value {
        json!({ "write": { "path": path, "content": content } })
    }

    fn hook(event: &str, tool: &str, args: &Value) -> Value {
        hook_of_call(event, tool, "call-1", args)
    }

    fn hook_of_call(event: &str, tool: &str, call_id: &str, args: &Value) -> Value {
        json!({
            "hook": event,
            "tool_name": tool,
            "tool_call_id": call_id,
            "task_id": TASK_ID,
            "args": args,
        })
    }

    /// Runs the plugin with the environment of `repo`'s daemon, then waits for
    /// the daemon to take the checkpoints. Returns what the plugin still holds.
    fn run_plugin(repo: &TestRepo, ctx_cwd: &Path, helper: &str, steps: Vec<Value>) -> Value {
        run_spec(
            repo,
            json!({ "ctx_cwd": ctx_cwd, "helper": helper, "steps": steps }),
        )
    }

    /// `run_plugin` for a spec that sets more of what the fixture offers.
    fn run_spec(repo: &TestRepo, spec: Value) -> Value {
        let isolated = tempfile::tempdir().unwrap();
        let command_env = repo.git_ai_command_without_pre_sync_for_test(&[], &[]);
        let binary = serde_json::to_string(command_env.get_program().to_str().unwrap()).unwrap();
        let plugin_path = isolated.path().join("__init__.py");
        fs::write(
            &plugin_path,
            include_str!("../../agent-support/hermes/__init__.py")
                .replace("\"__GIT_AI_BINARY_PATH__\"", &binary),
        )
        .unwrap();

        let mut command = Command::new("python3");
        for (key, value) in command_env.get_envs() {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
        let output = command
            .arg(fixture_path("hermes-plugin-harness.py"))
            .arg(&plugin_path)
            .arg(spec.to_string())
            .current_dir(isolated.path())
            .output()
            .expect("the Hermes plugin tests need python3");
        assert!(
            output.status.success(),
            "plugin harness failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        repo.sync_daemon_force();
        serde_json::from_slice(&output.stdout).expect("the harness prints one JSON object")
    }

    /// A repository that holds the committed file `notes.txt`.
    fn repo_with_notes() -> TestRepo {
        let repo = TestRepo::new();
        fs::write(repo.canonical_path().join("notes.txt"), "head\ntail\n").unwrap();
        repo.stage_all_and_commit("Initial commit").unwrap();
        repo.filename("notes.txt").assert_committed_lines(lines![
            "head".unattributed_human(),
            "tail".unattributed_human(),
        ]);
        repo
    }

    /// One `write_file` call that names `notes.txt` relative to the directory
    /// that the call resolves against, then a commit and the attribution check.
    fn assert_relative_write_is_ai(
        repo: &TestRepo,
        ctx_cwd: &Path,
        helper: &str,
        recorded: Option<&Path>,
    ) {
        let args = json!({ "path": "notes.txt" });
        let mut steps: Vec<Value> = recorded.map(set_base).into_iter().collect();
        steps.extend([
            hook("pre_tool_call", "write_file", &args),
            write(
                &repo.canonical_path().join("notes.txt"),
                "head\nai line\ntail\n",
            ),
            hook("post_tool_call", "write_file", &args),
        ]);
        run_plugin(repo, ctx_cwd, helper, steps);

        repo.stage_all_and_commit("Hermes edit").unwrap();
        repo.filename("notes.txt").assert_committed_lines(lines![
            "head".unattributed_human(),
            "ai line".ai(),
            "tail".unattributed_human(),
        ]);
    }

    #[test]
    fn test_hermes_plugin_sends_the_directory_that_hermes_resolves_a_relative_path_against() {
        let launch_dir = TestRepo::new();
        let repo = repo_with_notes();
        assert_relative_write_is_ai(
            &repo,
            &launch_dir.canonical_path(),
            "present",
            Some(&repo.canonical_path()),
        );
    }

    #[test]
    fn test_hermes_plugin_sends_the_start_directory_of_a_terminal_call_that_ends_in_cd() {
        let launch_dir = TestRepo::new();
        let repo = repo_with_notes();
        let elsewhere = tempfile::tempdir().unwrap();
        let args = json!({
            "command": format!("echo 'ai line' >> notes.txt && cd {}", elsewhere.path().display())
        });
        let held = run_plugin(
            &repo,
            &launch_dir.canonical_path(),
            "present",
            vec![
                set_base(&repo.canonical_path()),
                hook("pre_tool_call", "terminal", &args),
                write(
                    &repo.canonical_path().join("notes.txt"),
                    "head\ntail\nai line\n",
                ),
                // Hermes records the directory where the command ended.
                set_base(elsewhere.path()),
                hook("post_tool_call", "terminal", &args),
            ],
        );
        assert_eq!(held["cached_calls"], 0, "the post hook drops the cwd");

        repo.stage_all_and_commit("Hermes terminal").unwrap();
        repo.filename("notes.txt").assert_committed_lines(lines![
            "head".unattributed_human(),
            "tail".unattributed_human(),
            "ai line".ai(),
        ]);
    }

    #[test]
    fn test_hermes_plugin_sends_the_session_key_directory_of_a_terminal_call_in_a_gateway_session()
    {
        let launch_dir = TestRepo::new();
        let repo = repo_with_notes();
        let args = json!({ "command": "echo 'ai line' >> notes.txt" });
        run_spec(
            &repo,
            json!({
                "ctx_cwd": launch_dir.canonical_path(),
                "helper": "present",
                "session_key": SESSION_KEY,
                "steps": [
                    // The terminal tool records where an earlier `cd` ended
                    // under the session key, which is not the task id.
                    set_base_under(SESSION_KEY, &repo.canonical_path()),
                    hook("pre_tool_call", "terminal", &args),
                    write(
                        &repo.canonical_path().join("notes.txt"),
                        "head\ntail\nai line\n",
                    ),
                    hook("post_tool_call", "terminal", &args),
                ],
            }),
        );

        repo.stage_all_and_commit("Hermes gateway terminal")
            .unwrap();
        repo.filename("notes.txt").assert_committed_lines(lines![
            "head".unattributed_human(),
            "tail".unattributed_human(),
            "ai line".ai(),
        ]);
    }

    /// One `terminal` call of a delegated child, in a session whose key is
    /// `session_key`. The child inherits that key from its parent, and its own
    /// task id is `TASK_ID`. The record under `read_key` holds the repository
    /// and the other one holds a folder that is not a repository, so the call
    /// is attributed only where the plugin reads the record that `rule` names.
    fn assert_delegated_child_terminal_call_is_ai(rule: &str, session_key: &str, read_key: &str) {
        let launch_dir = TestRepo::new();
        let repo = repo_with_notes();
        let elsewhere = tempfile::tempdir().unwrap();
        let other_key = if read_key == TASK_ID {
            session_key
        } else {
            TASK_ID
        };
        let args = json!({ "command": "echo 'ai line' >> notes.txt" });
        run_spec(
            &repo,
            json!({
                "ctx_cwd": launch_dir.canonical_path(),
                "helper": "present",
                "session_key": session_key,
                "delegated_child": true,
                "terminal_rule": rule,
                "steps": [
                    set_base_under(other_key, elsewhere.path()),
                    set_base_under(read_key, &repo.canonical_path()),
                    hook("pre_tool_call", "terminal", &args),
                    write(
                        &repo.canonical_path().join("notes.txt"),
                        "head\ntail\nai line\n",
                    ),
                    hook("post_tool_call", "terminal", &args),
                ],
            }),
        );

        repo.stage_all_and_commit("Hermes child terminal").unwrap();
        repo.filename("notes.txt").assert_committed_lines(lines![
            "head".unattributed_human(),
            "tail".unattributed_human(),
            "ai line".ai(),
        ]);
    }

    #[test]
    fn test_hermes_plugin_sends_the_task_id_directory_of_a_delegated_child_terminal_call_in_a_gateway_session()
     {
        assert_delegated_child_terminal_call_is_ai("per_child", SESSION_KEY, TASK_ID);
    }

    #[test]
    fn test_hermes_plugin_sends_the_task_id_directory_of_a_delegated_child_terminal_call_in_the_cli()
     {
        // The CLI binds the session id of the parent, which is its task id.
        assert_delegated_child_terminal_call_is_ai("per_child", "parent-task-id", TASK_ID);
    }

    #[test]
    fn test_hermes_plugin_sends_the_session_key_directory_of_a_delegated_child_terminal_call_where_terminal_has_no_per_child_key()
     {
        assert_delegated_child_terminal_call_is_ai("session_key", SESSION_KEY, SESSION_KEY);
    }

    /// One `terminal` call of a top-level agent in a gateway session, where the
    /// delegation helper of Hermes is `delegation_helper`. The record under the
    /// session key holds the repository and the record under the task id holds
    /// a folder that is not a repository, so the call is attributed only where
    /// the plugin keeps the session-key rule.
    fn assert_gateway_terminal_call_is_ai_where_the_delegation_helper_is(delegation_helper: &str) {
        let launch_dir = TestRepo::new();
        let repo = repo_with_notes();
        let elsewhere = tempfile::tempdir().unwrap();
        let args = json!({ "command": "echo 'ai line' >> notes.txt" });
        run_spec(
            &repo,
            json!({
                "ctx_cwd": launch_dir.canonical_path(),
                "helper": "present",
                "session_key": SESSION_KEY,
                "delegation_helper": delegation_helper,
                "steps": [
                    set_base(elsewhere.path()),
                    set_base_under(SESSION_KEY, &repo.canonical_path()),
                    hook("pre_tool_call", "terminal", &args),
                    write(
                        &repo.canonical_path().join("notes.txt"),
                        "head\ntail\nai line\n",
                    ),
                    hook("post_tool_call", "terminal", &args),
                ],
            }),
        );

        repo.stage_all_and_commit("Hermes gateway terminal")
            .unwrap();
        repo.filename("notes.txt").assert_committed_lines(lines![
            "head".unattributed_human(),
            "tail".unattributed_human(),
            "ai line".ai(),
        ]);
    }

    #[test]
    fn test_hermes_plugin_keeps_the_session_key_directory_of_a_terminal_call_where_the_delegation_helper_raises()
     {
        assert_gateway_terminal_call_is_ai_where_the_delegation_helper_is("raises");
    }

    #[test]
    fn test_hermes_plugin_keeps_the_session_key_directory_of_a_terminal_call_where_the_delegation_helper_is_missing()
     {
        assert_gateway_terminal_call_is_ai_where_the_delegation_helper_is("missing");
    }

    #[test]
    fn test_hermes_plugin_sends_the_task_id_directory_of_a_file_tool_in_a_gateway_session() {
        let launch_dir = TestRepo::new();
        let repo = repo_with_notes();
        let elsewhere = tempfile::tempdir().unwrap();
        let args = json!({ "path": "notes.txt" });
        run_spec(
            &repo,
            json!({
                "ctx_cwd": launch_dir.canonical_path(),
                "helper": "present",
                "session_key": SESSION_KEY,
                "steps": [
                    // The file tools read the task id record, never the one
                    // of the session key, which only `terminal` writes.
                    set_base_under(SESSION_KEY, elsewhere.path()),
                    set_base(&repo.canonical_path()),
                    hook("pre_tool_call", "write_file", &args),
                    write(
                        &repo.canonical_path().join("notes.txt"),
                        "head\nai line\ntail\n",
                    ),
                    hook("post_tool_call", "write_file", &args),
                ],
            }),
        );

        repo.stage_all_and_commit("Hermes gateway edit").unwrap();
        repo.filename("notes.txt").assert_committed_lines(lines![
            "head".unattributed_human(),
            "ai line".ai(),
            "tail".unattributed_human(),
        ]);
    }

    #[test]
    fn test_hermes_plugin_falls_back_to_the_session_cwd_where_the_terminal_helpers_raise() {
        let repo = repo_with_notes();
        let args = json!({ "command": "echo 'ai line' >> notes.txt" });
        run_spec(
            &repo,
            json!({
                "ctx_cwd": repo.canonical_path(),
                "helper": "present",
                "session_key": SESSION_KEY,
                "terminal_helpers": "raises",
                "steps": [
                    hook("pre_tool_call", "terminal", &args),
                    write(
                        &repo.canonical_path().join("notes.txt"),
                        "head\ntail\nai line\n",
                    ),
                    hook("post_tool_call", "terminal", &args),
                ],
            }),
        );

        repo.stage_all_and_commit("Hermes terminal").unwrap();
        repo.filename("notes.txt").assert_committed_lines(lines![
            "head".unattributed_human(),
            "tail".unattributed_human(),
            "ai line".ai(),
        ]);
    }

    #[test]
    fn test_hermes_plugin_holds_at_most_its_bound_of_call_directories() {
        // The bound of the plugin's cache of the cwd of calls that have no post hook yet.
        const MAX_CACHED_CALLS: usize = 512;
        let repo = TestRepo::new();
        let args = json!({ "command": "true" });
        let steps: Vec<Value> = (0..MAX_CACHED_CALLS + 10)
            .map(|n| hook_of_call("pre_tool_call", "terminal", &format!("call-{n}"), &args))
            .collect();

        let held = run_spec(
            &repo,
            json!({
                "ctx_cwd": repo.canonical_path(),
                "helper": "present",
                "checkpoint": false,
                "steps": steps,
            }),
        );

        assert_eq!(held["cached_calls"], MAX_CACHED_CALLS);
    }

    #[test]
    fn test_hermes_plugin_falls_back_to_the_session_cwd_where_hermes_records_none() {
        let repo = repo_with_notes();
        assert_relative_write_is_ai(&repo, &repo.canonical_path(), "present", None);
    }

    #[test]
    fn test_hermes_plugin_falls_back_to_the_session_cwd_where_the_helper_is_missing() {
        let repo = repo_with_notes();
        assert_relative_write_is_ai(&repo, &repo.canonical_path(), "missing", None);
    }

    #[test]
    fn test_hermes_plugin_falls_back_to_the_session_cwd_where_the_helper_raises() {
        let repo = repo_with_notes();
        assert_relative_write_is_ai(&repo, &repo.canonical_path(), "raises", None);
    }

    #[test]
    fn test_hermes_plugin_falls_back_to_the_session_cwd_for_a_directory_the_host_lacks() {
        let repo = repo_with_notes();
        // A container backend records a path that exists only in the container.
        let container_dir = repo.canonical_path().join("no-such-dir-in-this-host");
        assert_relative_write_is_ai(
            &repo,
            &repo.canonical_path(),
            "present",
            Some(&container_dir),
        );
    }
}
