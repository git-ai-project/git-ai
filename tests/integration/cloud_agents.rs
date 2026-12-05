//! Task13f (W51) C1 Claude Code on the web and C3 Cursor Background Agent: the files a
//! customer commits (`agent-support/cloud/`) and the cloud surface on checkpoints.
//! Payloads have the shape of the local presets' captures, with made-up values.

use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use crate::test_utils::isolated_metrics_db_path;
use git_ai::metrics::MetricEvent;
use git_ai::metrics::attrs::attr_pos;
use git_ai::metrics::db::MetricsDatabase;
use git_ai::metrics::events::checkpoint_pos;
use git_ai::metrics::types::MetricEventId;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CLAUDE_WEB: [(&str, &str); 1] = [("CLAUDE_CODE_REMOTE", "true")];
const CURSOR_CLOUD: [(&str, &str); 2] = [("HOSTNAME", "cursor"), ("CURSOR_AGENT", "1")];

fn cloud_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("agent-support/cloud")
}

fn claude_payload(repo: &TestRepo, event: &str, file: &Path) -> String {
    json!({
        "cwd": repo.canonical_path(),
        "hook_event_name": event,
        "session_id": "task13f-claude-web",
        "tool_name": "Write",
        "tool_input": {"file_path": file, "content": "alpha\n"},
        "transcript_path": Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/example-claude-code.jsonl"),
    })
    .to_string()
}

fn cursor_payload(repo: &TestRepo, event: &str, file: &Path) -> String {
    json!({
        "conversation_id": "task13f-cursor-cloud",
        "generation_id": "task13f-cursor-cloud",
        "workspace_roots": [repo.canonical_path()],
        "hook_event_name": event,
        "model": "claude-5-sonnet",
        "tool_name": "Write",
        "tool_use_id": "write-1",
        "tool_input": {"file_path": file},
        "transcript_path": null,
    })
    .to_string()
}

/// The agent writes `a.txt` between its before and after hooks, with `envs` set on
/// the hook processes as the cloud runner sets them.
fn agent_writes(
    repo: &TestRepo,
    preset: &str,
    events: [&str; 2],
    payload: fn(&TestRepo, &str, &Path) -> String,
    envs: &[(&str, &str)],
) {
    let file = repo.canonical_path().join("a.txt");
    for event in events {
        if event == events[1] {
            fs::write(&file, "alpha\n").unwrap();
        }
        let input = payload(repo, event, &file);
        // A preset that refuses the hook (outside its cloud) is not a failure here.
        let _ = repo.git_ai_with_env(&["checkpoint", preset, "--hook-input", &input], envs);
    }
}

/// The AI checkpoint events recorded for one agent edit, and the committed lines.
fn ai_checkpoints(
    preset: &str,
    events: [&str; 2],
    payload: fn(&TestRepo, &str, &Path) -> String,
    envs: &[(&str, &str)],
) -> Vec<MetricEvent> {
    let (_db_dir, db_path) = isolated_metrics_db_path();
    let repo = TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", &db_path)]);
    agent_writes(&repo, preset, events, payload, envs);
    repo.stage_all_and_commit("Agent edit").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(crate::lines!["alpha".ai()]);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let found: Vec<MetricEvent> = MetricsDatabase::open_at_path(Path::new(&db_path))
            .unwrap()
            .get_metric_history(0, None, &[MetricEventId::Checkpoint as u16])
            .unwrap()
            .into_iter()
            .map(|record| record.event)
            .filter(|event| event.values[&checkpoint_pos::KIND.to_string()] == "ai_agent")
            .collect();
        if !found.is_empty() {
            return found;
        }
        assert!(Instant::now() < deadline, "no checkpoint event recorded");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn surfaces(events: &[MetricEvent]) -> Vec<Option<String>> {
    events
        .iter()
        .map(|event| {
            event
                .attrs
                .get(&attr_pos::HOST_SURFACE.to_string())
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

const CLAUDE_EVENTS: [&str; 2] = ["PreToolUse", "PostToolUse"];
const CURSOR_EVENTS: [&str; 2] = ["preToolUse", "postToolUse"];

// --- C1 Claude Code on the web -----------------------------------------------

#[test]
fn test_claude_web_checkpoints_name_the_cloud_surface() {
    let events = ai_checkpoints("claude", CLAUDE_EVENTS, claude_payload, &CLAUDE_WEB);
    assert!(
        surfaces(&events)
            .iter()
            .all(|s| s.as_deref() == Some("claude-web"))
    );
}

#[test]
fn test_local_claude_checkpoints_name_no_surface() {
    let local = [("CLAUDE_CODE_REMOTE", "false")];
    let events = ai_checkpoints("claude", CLAUDE_EVENTS, claude_payload, &local);
    assert!(surfaces(&events).iter().all(Option::is_none));
}

// --- C3 Cursor Background Agent ------------------------------------------------

#[test]
fn test_cursor_cloud_checkpoints_name_the_cloud_surface() {
    let events = ai_checkpoints(
        "cursor-background",
        CURSOR_EVENTS,
        cursor_payload,
        &CURSOR_CLOUD,
    );
    assert!(
        surfaces(&events)
            .iter()
            .all(|s| s.as_deref() == Some("cursor-agent"))
    );
}

/// The committed `.cursor/hooks.json` also loads in a developer's local Cursor: there
/// the `cursor-background` hook must record nothing.
#[test]
fn test_cursor_background_hook_records_nothing_outside_the_cloud() {
    let repo = TestRepo::new();
    let laptop = [("HOSTNAME", "laptop"), ("CURSOR_AGENT", "")];
    agent_writes(
        &repo,
        "cursor-background",
        CURSOR_EVENTS,
        cursor_payload,
        &laptop,
    );
    repo.stage_all_and_commit("Local edit").unwrap();
    repo.filename("a.txt")
        .assert_committed_lines(crate::lines!["alpha".unattributed_human()]);
}

// --- Files customers commit ----------------------------------------------------

fn commands(hooks: &Value, event: &str) -> Vec<String> {
    hooks[event]
        .as_array()
        .unwrap_or_else(|| panic!("no {event} hooks"))
        .iter()
        .flat_map(|entry| match entry.get("hooks") {
            Some(inner) => inner.as_array().unwrap().clone(),
            None => vec![entry.clone()],
        })
        .map(|hook| hook["command"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn test_claude_settings_bootstrap_at_start_and_flush_at_stop() {
    let raw = fs::read_to_string(cloud_dir().join("claude-web/.claude/settings.json")).unwrap();
    let hooks = serde_json::from_str::<Value>(&raw).unwrap()["hooks"].clone();
    let script = "\"$CLAUDE_PROJECT_DIR\"/.claude/hooks/trackai-cloud.sh claude-web";
    assert_eq!(commands(&hooks, "SessionStart"), [script.to_string()]);
    assert_eq!(commands(&hooks, "Stop"), [format!("{script} await")]);
}

#[test]
fn test_cursor_environment_bootstraps_and_stop_flushes() {
    let dir = cloud_dir().join("cursor-background/.cursor");
    let environment: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("environment.json")).unwrap()).unwrap();
    assert_eq!(
        environment["install"],
        "bash .cursor/trackai-cloud.sh cursor-background"
    );
    let hooks: Value =
        serde_json::from_str(&fs::read_to_string(dir.join("hooks.json")).unwrap()).unwrap();
    assert!(
        commands(&hooks["hooks"], "stop")
            .contains(&"bash .cursor/trackai-cloud.sh cursor-background await".to_string())
    );
}

// --- The bootstrap script --------------------------------------------------------

#[cfg(unix)]
mod bootstrap {
    use super::cloud_dir;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    const TAG: &str = "v0.0.0-task13f";

    /// A fake release installer: records that it ran and whether the superuser
    /// override reached it.
    const FAKE_INSTALLER: &str = "#!/usr/bin/env bash\necho \"ran superuser=${GIT_AI_ALLOW_SUPERUSER:-}\" > \"$HOME/installer-ran\"\n";

    struct Sandbox {
        dir: tempfile::TempDir,
    }

    impl Sandbox {
        /// A home folder, a fake installer and the script with its pins filled in.
        /// `pinned_sha` replaces the installer's real SHA-256 when given.
        fn new(pinned_sha: Option<&str>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let installer = dir.path().join("install.sh");
            fs::write(&installer, FAKE_INSTALLER).unwrap();
            let sha = sha256(&installer);
            let script = fs::read_to_string(cloud_dir().join("trackai-cloud.sh"))
                .unwrap()
                .replace("__GIT_AI_TAG__", TAG)
                .replace(
                    "__INSTALLER_URL__",
                    &format!("file://{}", installer.display()),
                )
                .replace("__INSTALLER_SHA256__", pinned_sha.unwrap_or(&sha));
            fs::write(dir.path().join("trackai-cloud.sh"), script).unwrap();
            Sandbox { dir }
        }

        /// The script as the committed template, pins not filled in.
        fn unpinned() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::copy(
                cloud_dir().join("trackai-cloud.sh"),
                dir.path().join("trackai-cloud.sh"),
            )
            .unwrap();
            Sandbox { dir }
        }

        fn home(&self) -> &Path {
            self.dir.path()
        }

        fn env_file(&self) -> PathBuf {
            self.home().join("claude-env")
        }

        fn run(&self, args: &[&str], envs: &[(&str, &str)]) -> Output {
            Command::new("bash")
                .arg(self.home().join("trackai-cloud.sh"))
                .args(args)
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("HOME", self.home())
                .env("CLAUDE_ENV_FILE", self.env_file())
                .envs(envs.iter().copied())
                .output()
                .unwrap()
        }

        fn installer_ran(&self) -> Option<String> {
            fs::read_to_string(self.home().join("installer-ran")).ok()
        }
    }

    fn sha256(path: &Path) -> String {
        let output = Command::new("shasum")
            .args(["-a", "256"])
            .arg(path)
            .output()
            .or_else(|_| Command::new("sha256sum").arg(path).output())
            .unwrap();
        String::from_utf8(output.stdout).unwrap()[..64].to_string()
    }

    #[test]
    fn test_does_nothing_outside_the_cloud() {
        let sandbox = Sandbox::new(None);
        for (route, envs) in [
            ("claude-web", vec![("CLAUDE_CODE_REMOTE", "false")]),
            ("cursor-background", vec![("HOSTNAME", "laptop")]),
        ] {
            for action in [vec![route], vec![route, "await"]] {
                let output = sandbox.run(&action, &envs);
                assert!(output.status.success(), "{route} {action:?}");
                assert!(output.stdout.is_empty() && output.stderr.is_empty());
            }
        }
        assert_eq!(sandbox.installer_ran(), None);
        assert!(!sandbox.env_file().exists());
    }

    #[test]
    fn test_installs_the_pinned_release_in_the_cloud() {
        let sandbox = Sandbox::new(None);
        let output = sandbox.run(&["claude-web"], &super::CLAUDE_WEB);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            sandbox.installer_ran().as_deref(),
            Some("ran superuser=1\n")
        );
        let env_file = fs::read_to_string(sandbox.env_file()).unwrap();
        assert_eq!(env_file, "export PATH=\"$HOME/.git-ai/bin:$PATH\"\n");

        let sandbox = Sandbox::new(None);
        let output = sandbox.run(&["cursor-background"], &super::CURSOR_CLOUD);
        assert!(output.status.success(), "{output:?}");
        assert!(sandbox.installer_ran().is_some());
    }

    #[test]
    fn test_refuses_an_installer_that_does_not_match_the_pin() {
        let sandbox = Sandbox::new(Some(&"0".repeat(64)));
        let output = sandbox.run(&["claude-web"], &super::CLAUDE_WEB);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("checksum"));
        assert_eq!(sandbox.installer_ran(), None);
        assert!(!sandbox.env_file().exists());
    }

    #[test]
    fn test_unpinned_template_fails_in_the_cloud_only() {
        let sandbox = Sandbox::unpinned();
        let output = sandbox.run(&["claude-web"], &super::CLAUDE_WEB);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("pin"));
        let output = sandbox.run(&["claude-web"], &[("CLAUDE_CODE_REMOTE", "false")]);
        assert!(output.status.success());
    }

    #[test]
    fn test_unknown_route_is_an_error() {
        let output = Sandbox::new(None).run(&["devin"], &[]);
        assert!(!output.status.success());
    }
}
