use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use git_ai::authorship::authorship_log_serialization::generate_session_id;
use git_ai::metrics::{
    PosEncoded, SessionEventValues, attrs::attr_pos, db::MetricsDatabase, types::MetricEventId,
};
use git_ai::streams::{StreamRecord, StreamsDatabase};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SESSION_ID: &str = "hermes-session-1";
const MODEL: &str = "claude-opus-4-5";

/// Runs `git-ai checkpoint hermes` the way the Hermes plugin does for one hook.
/// `extra` holds payload fields beyond the common set, such as
/// `session_store_path`, and is merged over them.
fn checkpoint_with(
    repo: &TestRepo,
    event: &str,
    tool: &str,
    call_id: &str,
    args: Value,
    extra: &Value,
) {
    let mut hook_input = json!({
        "hook_event_name": event,
        "session_id": SESSION_ID,
        "tool_name": tool,
        "tool_call_id": call_id,
        "tool_args": args,
        "cwd": repo.canonical_path().to_string_lossy(),
        "model": format!("anthropic/{MODEL}"),
    });
    hook_input
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    repo.git_ai(&[
        "checkpoint",
        "hermes",
        "--hook-input",
        &hook_input.to_string(),
    ])
    .unwrap_or_else(|e| panic!("{tool} {event} checkpoint should succeed: {e}"));
}

/// Pre hook, then the edit, then post hook, as Hermes runs one tool call.
fn tool_call_with(
    repo: &TestRepo,
    tool: &str,
    call_id: &str,
    args: Value,
    extra: &Value,
    edit: impl FnOnce(),
) {
    checkpoint_with(repo, "pre_tool_call", tool, call_id, args.clone(), extra);
    edit();
    checkpoint_with(repo, "post_tool_call", tool, call_id, args, extra);
}

fn tool_call(repo: &TestRepo, tool: &str, call_id: &str, args: Value, edit: impl FnOnce()) {
    tool_call_with(repo, tool, call_id, args, &json!({}), edit);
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

/// A Hermes `state.db` in `dir`, built from the v0.23.2 schema, with the given
/// `schema_version` row.
fn create_store(dir: &Path, version: i64) -> (PathBuf, rusqlite::Connection) {
    let path = dir.join("state.db");
    let conn = git_ai::sqlite::open_with_memory_limits(&path).unwrap();
    conn.execute_batch(&crate::test_utils::load_fixture("hermes-state/schema.sql"))
        .unwrap();
    conn.execute(
        "INSERT INTO schema_version (version) VALUES (?1)",
        [version],
    )
    .unwrap();
    (path, conn)
}

/// One `messages` row of `session`, as Hermes writes it.
fn add_message(
    conn: &rusqlite::Connection,
    session: &str,
    role: &str,
    uid: &str,
    tool_calls: Option<Value>,
    tool_call_id: Option<&str>,
) {
    conn.execute(
        "INSERT INTO sessions (id, source, started_at) VALUES (?1, 'cli', 0) \
         ON CONFLICT(id) DO NOTHING",
        [session],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages \
         (session_id, role, content, tool_calls, tool_call_id, tool_name, timestamp, message_uid) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1700000000.5, ?7)",
        rusqlite::params![
            session,
            role,
            format!("{role} text"),
            tool_calls.map(|calls| calls.to_string()),
            tool_call_id,
            tool_call_id.map(|_| "write_file"),
            uid,
        ],
    )
    .unwrap();
}

/// The rows of one write_file turn: user, assistant with a tool call, tool
/// result. Returns their event ids, which are their `message_uid` values.
fn add_write_file_turn(conn: &rusqlite::Connection, session: &str) -> BTreeSet<String> {
    add_message(conn, session, "user", "uid-user", None, None);
    add_message(
        conn,
        session,
        "assistant",
        "uid-assistant",
        Some(json!([{
            "id": "call-1",
            "type": "function",
            "function": { "name": "write_file", "arguments": "{}" }
        }])),
        None,
    );
    add_message(conn, session, "tool", "uid-tool", None, Some("call-1"));
    ["uid-user", "uid-assistant", "uid-tool"]
        .map(String::from)
        .into()
}

/// A repo whose daemon writes metrics to `<dir>/metrics.db`, with prompts kept.
fn repo_with_metrics(dir: &Path) -> (TestRepo, PathBuf) {
    let metrics_path = dir.join("metrics.db");
    let mut repo = TestRepo::new_with_daemon_env(&[(
        "GIT_AI_TEST_METRICS_DB_PATH",
        metrics_path.to_str().unwrap(),
    )]);
    repo.patch_git_ai_config(|patch| patch.exclude_prompts_in_repositories = Some(vec![]));
    (repo, metrics_path)
}

/// The session events that the daemon recorded for the Hermes session `external_id`.
fn session_events(
    metrics_path: &Path,
    external_id: &str,
) -> Vec<git_ai::metrics::db::MetricHistoryRecord> {
    let Ok(metrics) = MetricsDatabase::open_at_path(metrics_path) else {
        return Vec::new();
    };
    metrics
        .get_metric_history(0, None, &[MetricEventId::SessionEvent as u16])
        .unwrap()
        .into_iter()
        .filter(|record| {
            record
                .event
                .attrs
                .get(&attr_pos::EXTERNAL_SESSION_ID.to_string())
                .and_then(|value| value.as_str())
                == Some(external_id)
        })
        .collect()
}

/// Waits for `want` session events of the Hermes session `external_id`.
fn wait_for_session_events(
    metrics_path: &Path,
    external_id: &str,
    want: usize,
) -> Vec<git_ai::metrics::db::MetricHistoryRecord> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let records = session_events(metrics_path, external_id);
        if records.len() >= want {
            return records;
        }
        assert!(
            Instant::now() < deadline,
            "Transcript events missing: {} of {want}",
            records.len()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn external_event_id(record: &git_ai::metrics::db::MetricHistoryRecord) -> String {
    SessionEventValues::from_sparse(&record.event.values)
        .external_event_id
        .unwrap()
}

fn attr_str(record: &git_ai::metrics::db::MetricHistoryRecord, pos: usize) -> Option<&str> {
    record
        .event
        .attrs
        .get(&pos.to_string())
        .and_then(|value| value.as_str())
}

/// The stream row of the Hermes session `external_id`, once the daemon has
/// updated it and `ready` accepts it.
fn wait_for_stream(
    repo: &TestRepo,
    store: &Path,
    external_id: &str,
    ready: impl Fn(&StreamRecord) -> bool,
) -> StreamRecord {
    let tracking_path = git_ai::daemon::DaemonConfig::from_home(&repo.daemon_home_path())
        .internal_dir
        .join("transcripts-db");
    let canonical_store = store.canonicalize().unwrap().display().to_string();
    let session_key = generate_session_id(external_id, "hermes");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(tracking) = StreamsDatabase::open(&tracking_path)
            && let Some(stream) = tracking
                .get_stream(&session_key, "transcript", &canonical_store)
                .unwrap()
            && ready(&stream)
        {
            return stream;
        }
        assert!(
            Instant::now() < deadline,
            "The stream of {external_id} did not reach the expected state"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn test_hermes_transcript_shares_session_key_with_note() {
    let storage = tempfile::tempdir().unwrap();
    let (store, conn) = create_store(storage.path(), 33);
    let expected_ids = add_write_file_turn(&conn, SESSION_ID);
    // A row of another session in the same store must stay out of this stream.
    add_message(&conn, "other-session", "user", "uid-other", None, None);
    drop(conn);

    let (repo, metrics_path) = repo_with_metrics(storage.path());
    let path = repo.canonical_path().join("notes.txt");
    fs::write(&path, "base\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("notes.txt");
    file.assert_committed_lines(lines!["base".unattributed_human()]);

    let args = json!({ "path": path.to_string_lossy() });
    let extra = json!({ "session_store_path": store.to_string_lossy(), "parent_session_id": "" });
    tool_call_with(&repo, "write_file", "call-1", args, &extra, || {
        fs::write(&path, "base\nai line\n").unwrap();
    });
    let commit = repo.stage_all_and_commit("Hermes edit").unwrap();
    file.assert_committed_lines(lines!["base".unattributed_human(), "ai line".ai()]);
    assert_note_names_hermes_session(&commit);

    // The note and the transcript stream name the session by the same key.
    let session_key = generate_session_id(SESSION_ID, "hermes");
    assert_eq!(
        commit.authorship_log.metadata.sessions.keys().next(),
        Some(&session_key)
    );
    let records = wait_for_session_events(&metrics_path, SESSION_ID, expected_ids.len());
    assert_eq!(
        records
            .iter()
            .map(external_event_id)
            .collect::<BTreeSet<_>>(),
        expected_ids,
        "one event per row of this session, none of the other session"
    );
    for record in &records {
        assert_eq!(
            attr_str(record, attr_pos::SESSION_ID),
            Some(session_key.as_str())
        );
        assert_eq!(record.event.timestamp, 1_700_000_000);
    }
    let stream = wait_for_stream(&repo, &store, SESSION_ID, |s| s.last_processed_at > 0);
    assert_eq!(stream.stream_format, "HermesSqlite");
    assert_eq!(stream.processing_errors, 0, "{:?}", stream.last_error);
}

#[test]
fn test_hermes_unsupported_store_keeps_checkpoint_and_skips_transcript() {
    let storage = tempfile::tempdir().unwrap();
    let (store, conn) = create_store(storage.path(), 31);
    add_write_file_turn(&conn, SESSION_ID);
    drop(conn);

    let (repo, metrics_path) = repo_with_metrics(storage.path());
    let path = repo.canonical_path().join("notes.txt");
    fs::write(&path, "base\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("notes.txt");
    file.assert_committed_lines(lines!["base".unattributed_human()]);

    let args = json!({ "path": path.to_string_lossy() });
    let extra = json!({ "session_store_path": store.to_string_lossy() });
    tool_call_with(&repo, "write_file", "call-1", args, &extra, || {
        fs::write(&path, "base\nai line\n").unwrap();
    });
    let commit = repo.stage_all_and_commit("Hermes edit").unwrap();
    file.assert_committed_lines(lines!["base".unattributed_human(), "ai line".ai()]);
    assert_note_names_hermes_session(&commit);

    let stream = wait_for_stream(&repo, &store, SESSION_ID, |s| s.processing_errors > 0);
    let error = stream.last_error.unwrap_or_default();
    assert!(
        error.contains("schema version 31"),
        "the error names the version: {error}"
    );
    repo.sync_daemon();
    assert!(
        session_events(&metrics_path, SESSION_ID).is_empty(),
        "an unsupported store gives no transcript events"
    );
}

#[test]
fn test_hermes_subagent_session_links_parent() {
    const PARENT_ID: &str = "hermes-parent-session";
    let storage = tempfile::tempdir().unwrap();
    let (store, conn) = create_store(storage.path(), 33);
    let expected_ids = add_write_file_turn(&conn, SESSION_ID);
    drop(conn);

    let (repo, metrics_path) = repo_with_metrics(storage.path());
    let path = repo.canonical_path().join("notes.txt");
    fs::write(&path, "base\n").unwrap();
    repo.stage_all_and_commit("Initial commit").unwrap();
    let mut file = repo.filename("notes.txt");
    file.assert_committed_lines(lines!["base".unattributed_human()]);

    // The child session of a `delegate_task` call: the plugin sends its parent.
    let args = json!({ "path": path.to_string_lossy() });
    let extra =
        json!({ "session_store_path": store.to_string_lossy(), "parent_session_id": PARENT_ID });
    tool_call_with(&repo, "write_file", "call-1", args, &extra, || {
        fs::write(&path, "base\nai line\n").unwrap();
    });
    let commit = repo.stage_all_and_commit("Hermes subagent edit").unwrap();
    file.assert_committed_lines(lines!["base".unattributed_human(), "ai line".ai()]);
    assert_note_names_hermes_session(&commit);

    let stream = wait_for_stream(&repo, &store, SESSION_ID, |s| s.last_processed_at > 0);
    assert_eq!(stream.external_session_id, SESSION_ID);
    assert_eq!(
        stream.external_parent_session_id.as_deref(),
        Some(PARENT_ID)
    );
    for record in wait_for_session_events(&metrics_path, SESSION_ID, expected_ids.len()) {
        assert_eq!(
            attr_str(&record, attr_pos::EXTERNAL_PARENT_SESSION_ID),
            Some(PARENT_ID)
        );
    }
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

    #[test]
    fn test_hermes_plugin_sends_the_task_id_directory_of_a_delegated_child_terminal_call_where_hermes_looks_up_the_record()
     {
        assert_delegated_child_terminal_call_is_ai("tool_session_cwd", SESSION_KEY, TASK_ID);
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
                    // Before Hermes v1.0 the file tools read the task id record,
                    // never the one of the session key, which only `terminal`
                    // writes.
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

    /// From Hermes v1.0 the file tools read the record of the `terminal` tool,
    /// which a gateway session keeps under its session key.
    #[test]
    fn test_hermes_plugin_sends_the_session_key_directory_of_a_file_tool_from_hermes_v1_0() {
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
                "terminal_rule": "tool_session_cwd",
                "steps": [
                    set_base(elsewhere.path()),
                    set_base_under(SESSION_KEY, &repo.canonical_path()),
                    hook("pre_tool_call", "write_file", &args),
                    write(
                        &repo.canonical_path().join("notes.txt"),
                        "head\nai line\ntail\n",
                    ),
                    hook("post_tool_call", "write_file", &args),
                ],
            }),
        );

        repo.stage_all_and_commit("Hermes v1.0 gateway edit")
            .unwrap();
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

#[cfg(not(windows))]
mod installer {
    use crate::repos::test_repo::{
        DaemonTestScope, TestRepo, get_binary_path, real_git_executable,
    };
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Output;

    const MARKER: &str = "# git-ai-managed: hermes";
    const ENABLE_HINT: &str = "plugins enable git-ai";
    const UNSET_HINT: &str = "(run with HERMES_HOME unset)";

    /// A scratch HOME with a Hermes default root, a stub `hermes` that logs the
    /// environment it got, and a PATH with and one without that stub.
    struct Fixture {
        repo: TestRepo,
        home: PathBuf,
        root: PathBuf,
        log: PathBuf,
        path_with_stub: String,
        path_without_hermes: String,
    }

    impl Fixture {
        fn new() -> Self {
            let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
            let home = repo.test_home_path().clone();
            let log = home.join("hermes-calls.log");
            let git_bin = home.join("git-bin");
            let stub_bin = home.join("stub-bin");
            fs::create_dir_all(&git_bin).unwrap();
            fs::create_dir_all(&stub_bin).unwrap();
            std::os::unix::fs::symlink(locate_git(), git_bin.join("git")).unwrap();

            // Shell builtins only, so the stub needs nothing on PATH.
            let stub = format!(
                r#"#!/bin/sh
line="HERMES_HOME=$HERMES_HOME $*"
if [ -n "$HERMES_STUB_FAIL" ] && [ "$HERMES_HOME" = "$HERMES_STUB_FAIL" ]; then
  exit 1
fi
case "$*" in
  *"plugins enable"*)
    if [ -f "{log}" ]; then
      while IFS= read -r seen; do
        if [ "$seen" = "$line" ]; then
          echo "Plugin 'git-ai' is already enabled."
        fi
      done < "{log}"
    fi
    ;;
esac
echo "$line" >> "{log}"
"#,
                log = log.display()
            );
            let stub_path = stub_bin.join("hermes");
            fs::write(&stub_path, stub).unwrap();
            fs::set_permissions(&stub_path, fs::Permissions::from_mode(0o755)).unwrap();

            let join = |dirs: &[&Path]| {
                std::env::join_paths(dirs)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            };
            Self {
                root: home.join(".hermes"),
                path_with_stub: join(&[&stub_bin, &git_bin]),
                path_without_hermes: join(&[&git_bin]),
                repo,
                home,
                log,
            }
        }

        /// A profile directory under the default root, with one identity file.
        fn profile(&self, name: &str, identity_file: Option<&str>) -> PathBuf {
            let dir = self.root.join("profiles").join(name);
            fs::create_dir_all(&dir).unwrap();
            if let Some(file) = identity_file {
                fs::write(dir.join(file), "").unwrap();
            }
            dir
        }

        fn custom_home(&self) -> PathBuf {
            let dir = self.home.join("custom-hermes");
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// Runs the binary with `inherited` as extra environment, such as the
        /// `HERMES_HOME` that a Hermes session passes to its children.
        fn run(&self, args: &[&str], path: &str, inherited: &[(&str, &Path)]) -> Output {
            let inherited: Vec<(&str, String)> = inherited
                .iter()
                .map(|(key, value)| (*key, value.to_string_lossy().into_owned()))
                .collect();
            let mut envs: Vec<(&str, &str)> = vec![("PATH", path)];
            envs.extend(inherited.iter().map(|(key, value)| (*key, value.as_str())));
            let output = self
                .repo
                .git_ai_command_without_pre_sync_for_test(args, &envs)
                .output()
                .expect("run git-ai");
            assert!(
                output.status.success(),
                "git-ai {args:?} failed:\nstdout: {}\nstderr: {}",
                stdout(&output),
                stderr(&output)
            );
            output
        }

        fn calls(&self) -> Vec<String> {
            fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    fn locate_git() -> PathBuf {
        let git = Path::new(real_git_executable());
        if git.is_absolute() {
            return git.to_path_buf();
        }
        std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join(git))
            .find(|candidate| candidate.is_file())
            .expect("git on PATH")
    }

    fn stdout(output: &Output) -> String {
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn stderr(output: &Output) -> String {
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn plugin_dir(home: &Path) -> PathBuf {
        home.join("plugins").join("git-ai")
    }

    fn enable_call(home: &Path, profile: &str) -> String {
        format!("HERMES_HOME={} -p {profile} {ENABLE_HINT}", home.display())
    }

    fn remove_call(home: &Path, profile: &str) -> String {
        format!(
            "HERMES_HOME={} -p {profile} plugins remove git-ai",
            home.display()
        )
    }

    /// The call for a home that `-p` cannot name, which is told apart by
    /// `HERMES_HOME` alone.
    fn unpinned_call(home: &Path, command: &str) -> String {
        format!("HERMES_HOME={} {command}", home.display())
    }

    /// `<root>/profiles/<name>` homes that `hermes -p` does not resolve to the
    /// home itself, but that `hermes` runs in with `HERMES_HOME` alone: a name
    /// that is no profile id, the name `default`, a valid id with no identity
    /// file, a dot name that has a tombstone and each reserved name. Each comes
    /// with the identity file to write and whether it has a tombstone.
    const UNNAMEABLE_PROFILE_HOMES: [(&str, Option<&str>, bool); 9] = [
        ("Work", Some("config.yaml"), false),
        ("default", Some("config.yaml"), false),
        ("fresh", None, false),
        (".hidden", Some("config.yaml"), true),
        ("test", Some("config.yaml"), false),
        ("tmp", Some("config.yaml"), false),
        ("root", Some("config.yaml"), false),
        ("sudo", Some("config.yaml"), false),
        ("hermes", Some("config.yaml"), false),
    ];

    /// A Hermes root outside the default one, that holds a foreign
    /// `plugins/git-ai`, and the home `<root>/profiles/<name>` below it.
    fn profile_shaped_home(
        fx: &Fixture,
        name: &str,
        identity_file: Option<&str>,
        tombstoned: bool,
    ) -> (PathBuf, PathBuf) {
        let root = fx.home.join("other-root");
        write_foreign_plugin(&root);
        let home = root.join("profiles").join(name);
        fs::create_dir_all(&home).unwrap();
        if let Some(file) = identity_file {
            fs::write(home.join(file), "").unwrap();
        }
        if tombstoned {
            fs::create_dir_all(root.join("profiles/.deleted").join(name)).unwrap();
        }
        (root, home)
    }

    /// A `HOME` whose folder is named `profiles`, so that the default home
    /// `<HOME>/.hermes` is profile-shaped, with a foreign `plugins/git-ai` in the
    /// folder above it. Returns the `HOME`, the default home and that folder.
    fn default_home_under_profiles_dir(fx: &Fixture) -> (PathBuf, PathBuf, PathBuf) {
        let above = fx.home.join("above");
        write_foreign_plugin(&above);
        let home = above.join("profiles");
        let root = home.join(".hermes");
        fs::create_dir_all(&root).unwrap();
        (home, root, above)
    }

    fn refusal(folder: &Path) -> String {
        format!(
            "Refusing to overwrite unmanaged Hermes plugin: {}",
            folder.display()
        )
    }

    /// Writes a plugin folder the way git-ai does, with the marker on line 1.
    fn write_marked_plugin(home: &Path) {
        let dir = plugin_dir(home);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("__init__.py"),
            format!("{MARKER}\n# old version\n"),
        )
        .unwrap();
        fs::write(dir.join("plugin.yaml"), "name: git-ai\n").unwrap();
    }

    /// A `plugins/git-ai` folder that another tool wrote.
    fn write_foreign_plugin(home: &Path) {
        let dir = plugin_dir(home);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("__init__.py"), "# community plugin\n").unwrap();
        fs::write(dir.join("README"), "not ours\n").unwrap();
    }

    /// Every file under `dir` with its bytes, to compare a folder before and after.
    fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, base, out);
                } else {
                    out.insert(
                        path.strip_prefix(base).unwrap().to_path_buf(),
                        fs::read(&path).unwrap(),
                    );
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    fn assert_plugin_installed(home: &Path) {
        let init = fs::read_to_string(plugin_dir(home).join("__init__.py"))
            .unwrap_or_else(|e| panic!("no plugin in {}: {e}", home.display()));
        assert_eq!(init.lines().next(), Some(MARKER), "marker on line 1");
        assert!(
            init.contains(&format!("GIT_AI_BIN = \"{}\"", get_binary_path().display())),
            "binary path missing in {init}"
        );
        assert!(plugin_dir(home).join("plugin.yaml").is_file());
    }

    #[test]
    fn test_install_hooks_installs_and_enables_plugin_in_every_hermes_home() {
        let fx = Fixture::new();
        let a = fx.profile("a", Some("config.yaml"));
        let b = fx.profile("b", Some(".env"));
        let z = fx.profile("z", Some("config.yaml"));
        fs::create_dir_all(fx.root.join("profiles/.deleted/z")).unwrap();
        let cache = fx.profile("cache", None);
        // Hermes accepts lowercase profile ids only.
        let upper = fx.profile("Work", Some("config.yaml"));
        let custom = fx.custom_home();

        let output = fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &custom)],
        );

        for home in [&fx.root, &a, &b, &custom] {
            assert_plugin_installed(home);
        }
        for home in [&z, &cache, &upper, &fx.root.join("profiles/.deleted")] {
            assert!(!plugin_dir(home).exists(), "{} was written", home.display());
        }
        assert_eq!(
            fx.calls(),
            vec![
                enable_call(&fx.root, "default"),
                enable_call(&a, "a"),
                enable_call(&b, "b"),
                enable_call(&custom, "default"),
            ]
        );
        assert!(stdout(&output).contains("restart the Hermes gateway"));
    }

    #[test]
    fn test_install_hooks_pins_each_hermes_home_under_an_inherited_profile_home() {
        let fx = Fixture::new();
        let a = fx.profile("a", Some("config.yaml"));
        let b = fx.profile("b", Some(".env"));

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &a)],
        );

        assert_eq!(
            fx.calls(),
            vec![
                enable_call(&fx.root, "default"),
                enable_call(&a, "a"),
                enable_call(&b, "b"),
            ]
        );
    }

    #[test]
    fn test_install_hooks_is_idempotent_for_hermes() {
        let fx = Fixture::new();
        let a = fx.profile("a", Some("config.yaml"));
        fx.run(&["install-hooks"], &fx.path_with_stub, &[]);
        let files_after_first = snapshot(&fx.root);
        let calls_after_first = fx.calls();

        let output = fx.run(&["install-hooks"], &fx.path_with_stub, &[]);

        assert_eq!(snapshot(&fx.root), files_after_first, "files unchanged");
        let calls = fx.calls();
        assert_eq!(calls.len(), calls_after_first.len() * 2, "{calls:?}");
        assert_eq!(calls[calls_after_first.len()..], calls_after_first[..]);
        let out = stdout(&output);
        assert!(out.contains("Hermes: Hooks already up to date"), "{out}");
        for home in [&fx.root, &a] {
            assert!(
                out.contains(&format!("plugin already enabled for {}", home.display())),
                "{out}"
            );
        }
        assert!(!out.contains("restart the Hermes gateway"), "{out}");
    }

    #[test]
    fn test_install_hooks_dry_run_leaves_hermes_homes_unchanged() {
        let fx = Fixture::new();
        fx.profile("a", Some("config.yaml"));
        let before = snapshot(&fx.root);

        let output = fx.run(&["install-hooks", "--dry-run"], &fx.path_with_stub, &[]);

        assert_eq!(snapshot(&fx.root), before);
        assert!(fx.calls().is_empty());
        assert!(stdout(&output).contains("Hermes"));
    }

    #[test]
    fn test_install_hooks_prints_enable_command_when_hermes_is_missing_or_fails() {
        let fx = Fixture::new();
        let a = fx.profile("a", Some("config.yaml"));
        let custom = fx.custom_home();

        let missing = fx.run(
            &["install-hooks"],
            &fx.path_without_hermes,
            &[("HERMES_HOME", &custom)],
        );

        for home in [&fx.root, &a, &custom] {
            assert_plugin_installed(home);
        }
        let out = stdout(&missing);
        for command in [
            format!("hermes -p default {ENABLE_HINT} {UNSET_HINT}"),
            format!("hermes -p a {ENABLE_HINT} {UNSET_HINT}"),
            format!(
                "HERMES_HOME={} hermes -p default {ENABLE_HINT}",
                custom.display()
            ),
        ] {
            assert!(out.contains(&command), "missing `{command}` in:\n{out}");
        }
        assert!(fx.calls().is_empty());

        let failing = fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &custom), ("HERMES_STUB_FAIL", &a)],
        );

        let out = stdout(&failing);
        assert!(
            out.contains(&format!(
                "Unable to enable the git-ai plugin for {}",
                a.display()
            )),
            "{out}"
        );
        assert!(out.contains(&format!("hermes -p a {ENABLE_HINT} {UNSET_HINT}")));
        assert_eq!(
            fx.calls(),
            vec![
                enable_call(&fx.root, "default"),
                enable_call(&custom, "default"),
            ],
            "the other homes are enabled"
        );

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &custom)],
        );

        assert!(
            fx.calls().contains(&enable_call(&a, "a")),
            "a re-run repairs the failed enable"
        );
    }

    #[test]
    fn test_install_hooks_skips_a_hermes_file_without_execute_permission() {
        let fx = Fixture::new();
        let shadow_bin = fx.home.join("shadow-bin");
        fs::create_dir_all(&shadow_bin).unwrap();
        let shadow = shadow_bin.join("hermes");
        fs::write(&shadow, "not a program\n").unwrap();
        fs::set_permissions(&shadow, fs::Permissions::from_mode(0o644)).unwrap();
        let path = std::env::join_paths(
            std::iter::once(shadow_bin).chain(std::env::split_paths(&fx.path_with_stub)),
        )
        .unwrap();

        fx.run(&["install-hooks"], path.to_str().unwrap(), &[]);

        assert_eq!(
            fx.calls(),
            vec![enable_call(&fx.root, "default")],
            "the stub behind the file runs, as it does from a shell"
        );
    }

    #[test]
    fn test_install_hooks_refuses_unmanaged_hermes_plugin_per_home() {
        let fx = Fixture::new();
        let a = fx.profile("a", Some("config.yaml"));
        let b = fx.profile("b", Some(".env"));
        let c = fx.profile("c", Some("config.yaml"));
        write_foreign_plugin(&a);
        fs::create_dir_all(plugin_dir(&c)).unwrap();
        fs::write(plugin_dir(&c).join("plugin.yaml"), "name: git-ai\n").unwrap();
        let foreign_before = (snapshot(&plugin_dir(&a)), snapshot(&plugin_dir(&c)));

        let output = fx.run(&["install-hooks"], &fx.path_with_stub, &[]);

        let err = stderr(&output);
        assert!(err.contains(&refusal(&plugin_dir(&a))), "{err}");
        assert!(err.contains(&plugin_dir(&c).display().to_string()), "{err}");
        assert_eq!(
            (snapshot(&plugin_dir(&a)), snapshot(&plugin_dir(&c))),
            foreign_before
        );
        assert_plugin_installed(&b);
        assert_eq!(
            fx.calls(),
            vec![enable_call(&fx.root, "default"), enable_call(&b, "b")]
        );

        // The same layout in a dry run: same error, no write, no spawn.
        let fx = Fixture::new();
        let a = fx.profile("a", Some("config.yaml"));
        let b = fx.profile("b", Some(".env"));
        write_foreign_plugin(&a);
        let before = snapshot(&fx.root);

        let output = fx.run(&["install-hooks", "--dry-run"], &fx.path_with_stub, &[]);

        assert!(stderr(&output).contains(&refusal(&plugin_dir(&a))));
        assert_eq!(snapshot(&fx.root), before);
        assert!(!plugin_dir(&b).exists());
        assert!(fx.calls().is_empty());
    }

    #[test]
    fn test_uninstall_hooks_removes_only_marked_plugins() {
        let fx = Fixture::new();
        let a = fx.profile("a", Some("config.yaml"));
        let b = fx.profile("b", Some(".env"));
        let custom = fx.custom_home();
        for home in [&fx.root, &a, &custom] {
            write_marked_plugin(home);
        }
        // Hermes writes bytecode next to the plugin once it has loaded it.
        fs::create_dir_all(plugin_dir(&a).join("__pycache__")).unwrap();
        fs::write(plugin_dir(&a).join("__pycache__/x.pyc"), "").unwrap();
        write_foreign_plugin(&b);
        let foreign_before = snapshot(&plugin_dir(&b));

        fx.run(
            &["uninstall-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &custom)],
        );

        assert_eq!(
            fx.calls(),
            vec![
                remove_call(&fx.root, "default"),
                remove_call(&a, "a"),
                remove_call(&custom, "default"),
            ]
        );
        for home in [&fx.root, &a, &custom] {
            assert!(plugin_dir(home).symlink_metadata().is_err(), "{home:?}");
        }
        assert_eq!(snapshot(&plugin_dir(&b)), foreign_before);
    }

    #[test]
    fn test_uninstall_hooks_without_hermes_deletes_marked_folder_and_notes_entry() {
        let fx = Fixture::new();
        write_marked_plugin(&fx.root);
        let config = fx.root.join("config.yaml");
        let config_text = "plugins:\n  enabled:\n    - git-ai\n";
        fs::write(&config, config_text).unwrap();

        let output = fx.run(&["uninstall-hooks"], &fx.path_without_hermes, &[]);

        assert!(!plugin_dir(&fx.root).exists());
        let out = stdout(&output);
        assert!(out.contains("plugins.enabled"), "{out}");
        assert!(out.contains(&config.display().to_string()), "{out}");
        assert!(out.contains("loads nothing"), "{out}");
        assert_eq!(fs::read_to_string(&config).unwrap(), config_text);
    }

    #[test]
    fn test_hermes_hook_status_gates_install_and_uninstall() {
        // No home and no `hermes`: no Hermes line, and no home is created.
        let fx = Fixture::new();
        let output = fx.run(&["install-hooks"], &fx.path_without_hermes, &[]);
        assert!(!stdout(&output).contains("Hermes"), "{}", stdout(&output));
        assert!(!fx.root.exists());

        // A home without `hermes` still counts as an installed tool.
        fx.profile("a", Some("config.yaml"));
        let output = fx.run(&["install-hooks"], &fx.path_without_hermes, &[]);
        assert!(stdout(&output).contains("Hermes"), "{}", stdout(&output));

        // Uninstall skips a home that holds only a foreign folder.
        let fx = Fixture::new();
        let a = fx.profile("a", Some("config.yaml"));
        write_foreign_plugin(&a);
        let output = fx.run(&["uninstall-hooks"], &fx.path_with_stub, &[]);
        assert!(!stdout(&output).contains("Hermes"), "{}", stdout(&output));
        assert!(fx.calls().is_empty());
    }

    #[test]
    fn test_install_hooks_creates_the_default_home_where_hermes_has_none_yet() {
        let fx = Fixture::new();

        let output = fx.run(&["install-hooks"], &fx.path_with_stub, &[]);

        assert!(
            stdout(&output).contains("Hermes: Hooks updated"),
            "{}",
            stdout(&output)
        );
        let init = fs::read_to_string(plugin_dir(&fx.root).join("__init__.py")).unwrap();
        assert!(init.starts_with(MARKER), "{init}");
        assert!(plugin_dir(&fx.root).join("plugin.yaml").is_file());
        assert_eq!(fx.calls(), vec![enable_call(&fx.root, "default")]);

        let output = fx.run(&["install-hooks"], &fx.path_with_stub, &[]);

        assert!(
            stdout(&output).contains("Hermes: Hooks already up to date"),
            "{}",
            stdout(&output)
        );
    }

    #[test]
    fn test_install_hooks_creates_an_inherited_hermes_home_that_does_not_exist_yet() {
        let fx = Fixture::new();
        let custom = fx.home.join("custom-hermes");

        let output = fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &custom)],
        );

        assert!(
            stdout(&output).contains("Hermes: Hooks updated"),
            "{}",
            stdout(&output)
        );
        assert!(plugin_dir(&custom).join("__init__.py").is_file());
        assert!(!fx.root.exists());
        assert_eq!(fx.calls(), vec![enable_call(&custom, "default")]);
    }

    #[test]
    fn test_install_hooks_enables_a_profile_shaped_hermes_home_without_naming_a_profile() {
        for (name, identity_file, tombstoned) in UNNAMEABLE_PROFILE_HOMES {
            let fx = Fixture::new();
            let (root, home) = profile_shaped_home(&fx, name, identity_file, tombstoned);
            let root_plugin = snapshot(&plugin_dir(&root));

            fx.run(
                &["install-hooks"],
                &fx.path_with_stub,
                &[("HERMES_HOME", &home)],
            );

            assert_plugin_installed(&home);
            assert_eq!(
                fx.calls(),
                vec![unpinned_call(&home, ENABLE_HINT)],
                "profiles/{name}"
            );
            assert_eq!(snapshot(&plugin_dir(&root)), root_plugin, "profiles/{name}");
        }
    }

    #[test]
    fn test_install_hooks_prints_enable_command_without_profile_for_a_profile_shaped_home() {
        for (name, identity_file, tombstoned) in UNNAMEABLE_PROFILE_HOMES {
            let fx = Fixture::new();
            let (_root, home) = profile_shaped_home(&fx, name, identity_file, tombstoned);

            let output = fx.run(
                &["install-hooks"],
                &fx.path_without_hermes,
                &[("HERMES_HOME", &home)],
            );

            let out = stdout(&output);
            let command = unpinned_call(&home, &format!("hermes {ENABLE_HINT}"));
            assert!(out.contains(&command), "missing `{command}` in:\n{out}");
            assert!(!out.contains("-p "), "profiles/{name}:\n{out}");
        }
    }

    #[test]
    fn test_uninstall_hooks_removes_from_a_profile_shaped_home_and_not_its_root() {
        for (name, identity_file, tombstoned) in UNNAMEABLE_PROFILE_HOMES {
            let fx = Fixture::new();
            let (root, home) = profile_shaped_home(&fx, name, identity_file, tombstoned);
            write_marked_plugin(&home);
            let root_plugin = snapshot(&plugin_dir(&root));

            fx.run(
                &["uninstall-hooks"],
                &fx.path_with_stub,
                &[("HERMES_HOME", &home)],
            );

            assert_eq!(
                fx.calls(),
                vec![unpinned_call(&home, "plugins remove git-ai")],
                "profiles/{name}"
            );
            assert!(plugin_dir(&home).symlink_metadata().is_err());
            assert_eq!(snapshot(&plugin_dir(&root)), root_plugin, "profiles/{name}");
        }
    }

    #[test]
    fn test_install_hooks_enables_a_reserved_profile_of_the_default_root_without_naming_it() {
        let fx = Fixture::new();
        let reserved = fx.profile("test", Some("config.yaml"));

        let enabled = fx.run(&["install-hooks"], &fx.path_with_stub, &[]);

        assert!(stdout(&enabled).contains("Hermes: Hooks updated"));
        assert_plugin_installed(&reserved);
        assert_eq!(
            fx.calls(),
            vec![
                enable_call(&fx.root, "default"),
                unpinned_call(&reserved, ENABLE_HINT),
            ]
        );

        let printed = fx.run(&["install-hooks"], &fx.path_without_hermes, &[]);

        let out = stdout(&printed);
        let command = unpinned_call(&reserved, &format!("hermes {ENABLE_HINT}"));
        assert!(out.contains(&command), "missing `{command}` in:\n{out}");
        assert!(!out.contains("-p test"), "{out}");
    }

    #[test]
    fn test_install_hooks_enables_a_default_home_under_a_profiles_folder_without_naming_it() {
        let fx = Fixture::new();
        let (home, root, above) = default_home_under_profiles_dir(&fx);
        let above_plugin = snapshot(&plugin_dir(&above));

        fx.run(&["install-hooks"], &fx.path_with_stub, &[("HOME", &home)]);

        assert_plugin_installed(&root);
        assert_eq!(fx.calls(), vec![unpinned_call(&root, ENABLE_HINT)]);
        assert_eq!(snapshot(&plugin_dir(&above)), above_plugin);
    }

    #[test]
    fn test_install_hooks_prints_enable_command_without_profile_for_a_default_home_under_a_profiles_folder()
     {
        let fx = Fixture::new();
        let (home, root, _above) = default_home_under_profiles_dir(&fx);

        let output = fx.run(
            &["install-hooks"],
            &fx.path_without_hermes,
            &[("HOME", &home)],
        );

        let out = stdout(&output);
        let command = unpinned_call(&root, &format!("hermes {ENABLE_HINT}"));
        assert!(out.contains(&command), "missing `{command}` in:\n{out}");
        assert!(!out.contains("-p "), "{out}");
        assert!(!out.contains(UNSET_HINT), "{out}");
    }

    #[test]
    fn test_uninstall_hooks_removes_from_a_default_home_under_a_profiles_folder_and_not_above_it() {
        let fx = Fixture::new();
        let (home, root, above) = default_home_under_profiles_dir(&fx);
        write_marked_plugin(&root);
        let above_plugin = snapshot(&plugin_dir(&above));

        fx.run(&["uninstall-hooks"], &fx.path_with_stub, &[("HOME", &home)]);

        assert_eq!(
            fx.calls(),
            vec![unpinned_call(&root, "plugins remove git-ai")]
        );
        assert!(plugin_dir(&root).symlink_metadata().is_err());
        assert_eq!(snapshot(&plugin_dir(&above)), above_plugin);
    }

    #[test]
    fn test_install_hooks_names_a_live_profile_outside_the_default_root() {
        let fx = Fixture::new();
        let (_root, home) = profile_shaped_home(&fx, "work", Some("config.yaml"), false);

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &home)],
        );

        assert_eq!(fx.calls(), vec![enable_call(&home, "work")]);
    }

    /// `<root>/profiles/gone`, a home that `hermes` cannot run in: it has an
    /// identity file and a tombstone. Returns the root and the home.
    fn tombstoned_home(fx: &Fixture) -> (PathBuf, PathBuf) {
        profile_shaped_home(fx, "gone", Some("config.yaml"), true)
    }

    #[test]
    fn test_install_hooks_expands_a_tilde_hermes_home_that_does_not_exist_yet() {
        let fx = Fixture::new();
        let home = fx.home.join("tilde-home");

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", Path::new("~/tilde-home"))],
        );

        assert_plugin_installed(&home);
        assert_eq!(fx.calls(), vec![enable_call(&home, "default")]);
        assert!(
            !fx.repo.path().join("~").exists(),
            "a folder named ~ in the cwd"
        );
    }

    #[test]
    fn test_install_hooks_expands_a_tilde_hermes_home_beside_the_default_home() {
        let fx = Fixture::new();
        fs::create_dir_all(&fx.root).unwrap();
        let home = fx.home.join("tilde-home");
        fs::create_dir_all(&home).unwrap();

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", Path::new("~/tilde-home"))],
        );

        assert_plugin_installed(&home);
        assert_eq!(
            fx.calls(),
            vec![
                enable_call(&fx.root, "default"),
                enable_call(&home, "default")
            ]
        );
    }

    #[test]
    fn test_install_hooks_expands_a_lone_tilde_hermes_home() {
        let fx = Fixture::new();
        fs::create_dir_all(&fx.root).unwrap();

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", Path::new("~"))],
        );

        assert_plugin_installed(&fx.home);
        assert_eq!(
            fx.calls(),
            vec![
                enable_call(&fx.root, "default"),
                enable_call(&fx.home, "default")
            ]
        );
    }

    #[test]
    fn test_install_hooks_expands_a_variable_in_hermes_home_before_it_names_a_profile() {
        let fx = Fixture::new();
        let (_root, home) = profile_shaped_home(&fx, "work", Some("config.yaml"), false);

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[
                ("HERMES_TEST_BASE", &home),
                ("HERMES_HOME", Path::new("$HERMES_TEST_BASE")),
            ],
        );

        assert_eq!(fx.calls(), vec![enable_call(&home, "work")]);
    }

    #[test]
    fn test_install_hooks_expands_a_braced_variable_in_hermes_home() {
        let fx = Fixture::new();
        let home = fx.home.join("braced-home");

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[
                ("HERMES_TEST_BASE", &fx.home),
                ("HERMES_HOME", Path::new("${HERMES_TEST_BASE}/braced-home")),
            ],
        );

        assert_plugin_installed(&home);
        assert_eq!(fx.calls(), vec![enable_call(&home, "default")]);
    }

    #[test]
    fn test_install_hooks_reads_a_blank_hermes_home_as_unset() {
        let fx = Fixture::new();

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", Path::new("  "))],
        );

        assert_plugin_installed(&fx.root);
        assert_eq!(fx.calls(), vec![enable_call(&fx.root, "default")]);
    }

    #[test]
    fn test_install_hooks_prints_the_expanded_home_in_the_enable_command() {
        let fx = Fixture::new();
        let home = fx.home.join("tilde-home");
        fs::create_dir_all(&home).unwrap();

        let output = fx.run(
            &["install-hooks"],
            &fx.path_without_hermes,
            &[("HERMES_HOME", Path::new("~/tilde-home"))],
        );

        let out = stdout(&output);
        let command = format!(
            "HERMES_HOME={} hermes -p default {ENABLE_HINT}",
            home.display()
        );
        assert!(out.contains(&command), "missing `{command}` in:\n{out}");
    }

    #[test]
    fn test_uninstall_hooks_removes_from_a_tilde_hermes_home() {
        let fx = Fixture::new();
        fs::create_dir_all(&fx.root).unwrap();
        let home = fx.home.join("tilde-home");
        write_marked_plugin(&home);

        fx.run(
            &["uninstall-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", Path::new("~/tilde-home"))],
        );

        assert_eq!(fx.calls(), vec![remove_call(&home, "default")]);
        assert!(plugin_dir(&home).symlink_metadata().is_err());
    }

    #[test]
    fn test_install_hooks_skips_a_tombstoned_hermes_home() {
        let fx = Fixture::new();
        fs::create_dir_all(&fx.root).unwrap();
        let (root, home) = tombstoned_home(&fx);
        let root_plugin = snapshot(&plugin_dir(&root));

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &home)],
        );

        assert!(
            !plugin_dir(&home).exists(),
            "the tombstoned home was written"
        );
        assert_eq!(fx.calls(), vec![enable_call(&fx.root, "default")]);
        assert_eq!(snapshot(&plugin_dir(&root)), root_plugin);
    }

    #[test]
    fn test_install_hooks_writes_nothing_where_a_tombstoned_hermes_home_is_the_only_home() {
        let fx = Fixture::new();
        let (_root, home) = tombstoned_home(&fx);

        let output = fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &home)],
        );

        assert!(
            !plugin_dir(&home).exists(),
            "the tombstoned home was written"
        );
        assert!(fx.calls().is_empty(), "{:?}", fx.calls());
        assert!(!stdout(&output).contains("Unable to enable"));
    }

    #[test]
    fn test_install_hooks_prints_no_enable_command_for_a_tombstoned_hermes_home() {
        let fx = Fixture::new();
        fs::create_dir_all(&fx.root).unwrap();
        let (_root, home) = tombstoned_home(&fx);

        let output = fx.run(
            &["install-hooks"],
            &fx.path_without_hermes,
            &[("HERMES_HOME", &home)],
        );

        let out = stdout(&output);
        assert!(!out.contains(&home.display().to_string()), "{out}");
        assert!(!plugin_dir(&home).exists());
    }

    #[test]
    fn test_uninstall_hooks_leaves_a_tombstoned_hermes_home_alone() {
        let fx = Fixture::new();
        let (_root, home) = tombstoned_home(&fx);
        write_marked_plugin(&home);
        let before = snapshot(&plugin_dir(&home));

        let output = fx.run(
            &["uninstall-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &home)],
        );

        assert_eq!(snapshot(&plugin_dir(&home)), before);
        assert!(fx.calls().is_empty(), "{:?}", fx.calls());
        assert!(
            !stdout(&output).contains("plugins.enabled"),
            "{}",
            stdout(&output)
        );
    }

    #[test]
    fn test_uninstall_hooks_removes_from_a_reserved_profile_of_the_default_root_without_naming_it()
    {
        let fx = Fixture::new();
        let reserved = fx.profile("test", Some("config.yaml"));
        write_marked_plugin(&reserved);
        write_foreign_plugin(&fx.root);
        let root_plugin = snapshot(&plugin_dir(&fx.root));

        fx.run(&["uninstall-hooks"], &fx.path_with_stub, &[]);

        assert_eq!(
            fx.calls(),
            vec![unpinned_call(&reserved, "plugins remove git-ai")]
        );
        assert!(plugin_dir(&reserved).symlink_metadata().is_err());
        assert_eq!(snapshot(&plugin_dir(&fx.root)), root_plugin);
    }

    /// Values of `HERMES_HOME` that `hermes` would not read as the folder that
    /// the installer would take them for: each is no absolute path after one
    /// expansion, or it changes when `hermes` expands it again, since the
    /// installer hands the expanded value to `hermes`. Each comes with the
    /// folder that an installer which took the value as it stands would write.
    /// `run_with_hermes_home` sets the variables that the values name.
    fn unreadable_hermes_homes(fx: &Fixture) -> Vec<(&'static str, &'static str, PathBuf)> {
        let cwd = fx.repo.path();
        vec![
            ("relative path", "rel/home", cwd.join("rel/home")),
            (
                "unset variable",
                "$HERMES_TEST_UNSET/home",
                cwd.join("$HERMES_TEST_UNSET/home"),
            ),
            (
                "windows variable and backslash",
                "%HERMES_TEST_BASE%\\hermes",
                cwd.join("%HERMES_TEST_BASE%\\hermes"),
            ),
            (
                "windows variable and slash",
                "%HERMES_TEST_BASE%/hermes",
                cwd.join("%HERMES_TEST_BASE%/hermes"),
            ),
            (
                "tilde and a user",
                "~no-such-user/home",
                cwd.join("~no-such-user/home"),
            ),
            (
                "variable that holds a relative path",
                "$HERMES_TEST_RELATIVE",
                cwd.join("$HERMES_TEST_BASE/dx"),
            ),
            (
                "variable that holds an absolute path and a variable",
                "$HERMES_TEST_ABSOLUTE",
                fx.home.join("$HERMES_TEST_BASE"),
            ),
        ]
    }

    /// Runs `command` with `HERMES_HOME` set to `value`, and with the variables
    /// that the values of `unreadable_hermes_homes` name: `HERMES_TEST_BASE` is
    /// a scratch folder, and the two others hold a reference to it.
    fn run_with_hermes_home(fx: &Fixture, command: &str, value: &str) -> Output {
        let absolute = fx.home.join("$HERMES_TEST_BASE");
        fx.run(
            &[command],
            &fx.path_with_stub,
            &[
                ("HERMES_TEST_BASE", &fx.home),
                ("HERMES_TEST_RELATIVE", Path::new("$HERMES_TEST_BASE/dx")),
                ("HERMES_TEST_ABSOLUTE", &absolute),
                ("HERMES_HOME", Path::new(value)),
            ],
        )
    }

    /// Every `plugins/git-ai` folder under `dir`.
    fn plugin_folders(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            if path.ends_with("plugins/git-ai") {
                found.push(path);
            } else {
                found.extend(plugin_folders(&path));
            }
        }
        found
    }

    #[test]
    fn test_install_hooks_skips_a_hermes_home_that_hermes_would_read_as_another_folder() {
        let mut failures = Vec::new();
        for row in 0..unreadable_hermes_homes(&Fixture::new()).len() {
            let fx = Fixture::new();
            let (label, value, _landing) = unreadable_hermes_homes(&fx).remove(row);

            run_with_hermes_home(&fx, "install-hooks", value);

            let written: Vec<_> = [fx.repo.path(), fx.home.as_path()]
                .into_iter()
                .flat_map(plugin_folders)
                .collect();
            if !written.is_empty() {
                failures.push(format!("{label}: wrote {written:?}"));
            }
            if !fx.calls().is_empty() {
                failures.push(format!("{label}: ran hermes {:?}", fx.calls()));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn test_uninstall_hooks_skips_a_hermes_home_that_hermes_would_read_as_another_folder() {
        let mut failures = Vec::new();
        for row in 0..unreadable_hermes_homes(&Fixture::new()).len() {
            let fx = Fixture::new();
            let (label, value, landing) = unreadable_hermes_homes(&fx).remove(row);
            write_marked_plugin(&landing);
            let before = snapshot(&plugin_dir(&landing));

            run_with_hermes_home(&fx, "uninstall-hooks", value);

            if snapshot(&plugin_dir(&landing)) != before {
                failures.push(format!("{label}: changed {}", landing.display()));
            }
            if !fx.calls().is_empty() {
                failures.push(format!("{label}: ran hermes {:?}", fx.calls()));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn test_install_hooks_does_not_expand_a_tilde_user_hermes_home() {
        let fx = Fixture::new();

        // `root` is in the password database of every Unix host. A dry run
        // writes nothing and starts nothing.
        let output = fx.run(
            &["install-hooks", "--dry-run"],
            &fx.path_with_stub,
            &[("HERMES_HOME", Path::new("~root/hermes-home"))],
        );

        let out = stdout(&output);
        assert!(!out.contains("would enable"), "{out}");
    }

    /// A Hermes root outside the default one, that Hermes knows by its config
    /// file, with a foreign `plugins/git-ai`, and the home `<root>/profiles/new`
    /// below it, which does not exist.
    fn missing_profile_home(fx: &Fixture) -> (PathBuf, PathBuf) {
        let root = fx.home.join("other-root");
        write_foreign_plugin(&root);
        fs::write(root.join("config.yaml"), "").unwrap();
        (root.clone(), root.join("profiles").join("new"))
    }

    #[test]
    fn test_install_hooks_creates_no_profile_folder_where_hermes_has_none() {
        let fx = Fixture::new();
        let (root, home) = missing_profile_home(&fx);
        let root_plugin = snapshot(&plugin_dir(&root));

        let output = fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &home)],
        );

        assert!(!home.exists(), "the missing profile home was created");
        assert!(fx.calls().is_empty(), "{:?}", fx.calls());
        assert!(!stdout(&output).contains("Unable to enable"));
        assert_eq!(snapshot(&plugin_dir(&root)), root_plugin);
    }

    #[test]
    fn test_install_hooks_creates_no_profile_folder_beside_the_default_home() {
        let fx = Fixture::new();
        fs::create_dir_all(&fx.root).unwrap();
        let (_root, home) = missing_profile_home(&fx);

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &home)],
        );

        assert!(!home.exists(), "the missing profile home was created");
        assert_eq!(fx.calls(), vec![enable_call(&fx.root, "default")]);
    }

    #[test]
    fn test_uninstall_hooks_creates_no_profile_folder_where_hermes_has_none() {
        let fx = Fixture::new();
        let (root, home) = missing_profile_home(&fx);
        let root_plugin = snapshot(&plugin_dir(&root));

        fx.run(
            &["uninstall-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &home)],
        );

        assert!(!home.exists(), "the missing profile home was created");
        assert!(fx.calls().is_empty(), "{:?}", fx.calls());
        assert_eq!(snapshot(&plugin_dir(&root)), root_plugin);
    }

    #[test]
    fn test_install_hooks_creates_a_missing_dot_named_home_under_a_profiles_folder() {
        let fx = Fixture::new();
        let (root, _home) = missing_profile_home(&fx);
        let home = root.join("profiles").join(".hidden");

        fx.run(
            &["install-hooks"],
            &fx.path_with_stub,
            &[("HERMES_HOME", &home)],
        );

        // Hermes reads a dot name as no profile, so it does not refuse the home.
        assert_plugin_installed(&home);
        assert_eq!(fx.calls(), vec![unpinned_call(&home, ENABLE_HINT)]);
    }
}

/// On Windows, a Hermes launcher can be a `.cmd` file, which a program started
/// by the bare name `hermes` does not find. The `pip` install makes an `.exe`,
/// which the bare name finds.
#[cfg(windows)]
mod installer_windows {
    use crate::repos::test_repo::{DaemonTestScope, TestRepo};
    use std::fs;

    #[test]
    fn test_install_and_uninstall_hooks_run_a_hermes_that_is_only_a_cmd_launcher() {
        let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
        let home = repo.test_home_path().clone();
        let log = home.join("hermes-calls.log");
        let stub_dir = home.join("stub-bin");
        let hermes_home = home.join("custom-hermes");
        fs::create_dir_all(&stub_dir).unwrap();
        fs::create_dir_all(&hermes_home).unwrap();
        fs::write(
            stub_dir.join("hermes.cmd"),
            format!("@echo off\r\necho %*>> \"{}\"\r\n", log.display()),
        )
        .unwrap();
        let path = std::env::join_paths(
            std::iter::once(stub_dir)
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();

        for verb in ["install-hooks", "uninstall-hooks"] {
            let output = repo
                .git_ai_command_without_pre_sync_for_test(
                    &[verb],
                    &[
                        ("PATH", path.to_str().unwrap()),
                        ("HERMES_HOME", hermes_home.to_str().unwrap()),
                    ],
                )
                .output()
                .expect("run git-ai");
            assert!(output.status.success(), "{verb} failed: {output:?}");
        }

        let calls = fs::read_to_string(&log).unwrap_or_default();
        let calls: Vec<&str> = calls.lines().map(str::trim).collect();
        assert_eq!(calls, ["plugins enable git-ai", "plugins remove git-ai"]);
    }
}
