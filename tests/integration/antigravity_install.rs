//! Task13e A1: the Antigravity `hooks.json` entry. Antigravity blocks the user's
//! edit when a hook exits non-zero, is missing, or overruns its timeout, so the
//! installed command must never do any of those, and must print nothing.

use crate::repos::test_repo::{DaemonTestScope, TestRepo, get_binary_path};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const EVENTS: [&str; 3] = ["PreToolUse", "PostToolUse", "Stop"];

fn hooks_path(repo: &TestRepo) -> PathBuf {
    repo.test_home_path().join(".gemini/config/hooks.json")
}

/// Another vendor's entry, as Numbat writes it.
fn other_entry() -> Value {
    json!({
        "PreToolUse": [{"matcher": "*", "hooks": [
            {"type": "command", "command": "/opt/numbat/numbat hook", "timeout": 5}
        ]}],
        "Stop": [{"type": "command", "command": "/opt/numbat/numbat stop"}]
    })
}

fn repo_with_antigravity(hooks: Option<&str>) -> TestRepo {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    fs::create_dir_all(repo.test_home_path().join(".gemini/antigravity-cli")).unwrap();
    if let Some(hooks) = hooks {
        fs::create_dir_all(hooks_path(&repo).parent().unwrap()).unwrap();
        fs::write(hooks_path(&repo), hooks).unwrap();
    }
    repo
}

fn run_command(repo: &TestRepo, name: &str) {
    let output = repo
        .git_ai_command_without_pre_sync_for_test(&[name], &[])
        .output()
        .unwrap();
    assert!(output.status.success(), "{name} failed: {output:?}");
}

fn read_hooks(repo: &TestRepo) -> Value {
    serde_json::from_str(&fs::read_to_string(hooks_path(repo)).unwrap()).unwrap()
}

fn installed_command(hooks: &Value, event: &str) -> String {
    let group = &hooks["git-ai"][event][0];
    let handler = if event == "Stop" {
        group
    } else {
        assert_eq!(group["matcher"], "*");
        &group["hooks"][0]
    };
    assert_eq!(handler["type"], "command");
    assert_eq!(handler["timeout"], 30);
    handler["command"].as_str().unwrap().to_string()
}

fn copy_env(from: &Command, to: &mut Command) {
    for (key, value) in from.get_envs() {
        match value {
            Some(value) => to.env(key, value),
            None => to.env_remove(key),
        };
    }
}

/// Run a hook command the way Antigravity documents it: `sh -c`, or `cmd /c`.
fn run_as_antigravity(repo: &TestRepo, command: &str, stdin: &str) -> Output {
    let (shell, flag) = if cfg!(windows) {
        ("cmd", "/c")
    } else {
        ("sh", "-c")
    };
    let template = repo.git_ai_command_without_pre_sync_for_test(&[], &[]);
    let mut process = Command::new(shell);
    process.args([flag, command]).current_dir(repo.path());
    copy_env(&template, &mut process);
    let mut child = process
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The process may already be gone (missing binary), so a broken pipe is fine.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    child.wait_with_output().unwrap()
}

fn assert_silent_success(output: &Output, context: &str) {
    assert!(output.status.success(), "{context}: {output:?}");
    assert!(output.stdout.is_empty(), "{context} printed: {output:?}");
}

#[test]
fn test_install_and_uninstall_keep_other_entries() {
    let repo = repo_with_antigravity(Some(&json!({"numbat": other_entry()}).to_string()));

    run_command(&repo, "install-hooks");
    let hooks = read_hooks(&repo);
    assert_eq!(hooks.as_object().unwrap().len(), 2);
    assert_eq!(hooks["numbat"], other_entry());
    for event in EVENTS {
        assert!(installed_command(&hooks, event).contains("checkpoint antigravity"));
    }

    run_command(&repo, "install-hooks");
    assert_eq!(read_hooks(&repo), hooks, "a second install changes nothing");

    run_command(&repo, "uninstall-hooks");
    assert_eq!(read_hooks(&repo), json!({"numbat": other_entry()}));
}

#[test]
fn test_install_leaves_an_unreadable_hooks_file_alone() {
    for original in ["{ not json", "[1, 2]"] {
        let repo = repo_with_antigravity(Some(original));
        let _ = repo
            .git_ai_command_without_pre_sync_for_test(&["install-hooks"], &[])
            .output()
            .unwrap();
        assert_eq!(fs::read_to_string(hooks_path(&repo)).unwrap(), original);
    }
}

#[test]
fn test_install_skips_a_machine_without_antigravity() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    let output = repo
        .git_ai_command_without_pre_sync_for_test(&["install-hooks"], &[("PATH", "/usr/bin:/bin")])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!hooks_path(&repo).exists());
}

/// No daemon runs here, so every event takes the "daemon is down" path.
#[test]
fn test_installed_command_is_silent_and_succeeds_for_every_event() {
    let repo = repo_with_antigravity(None);
    run_command(&repo, "install-hooks");
    let hooks = read_hooks(&repo);
    let file = repo.canonical_path().join("a.txt");
    for event in EVENTS {
        let payload = json!({
            "hookEventName": event,
            "conversationId": "conv",
            "cwd": repo.canonical_path(),
            "transcriptPath": "/nowhere/transcript.jsonl",
            "modelName": "gemini-4-hydrogen-high",
            "stepIdx": 2,
            "toolCall": {"id": "call", "name": "write_file", "args": {"Path": file, "Content": "x"}},
        })
        .to_string();
        let command = installed_command(&hooks, event);
        for stdin in [payload.as_str(), "", "not json"] {
            assert_silent_success(&run_as_antigravity(&repo, &command, stdin), event);
        }
    }
}

#[test]
fn test_installed_command_survives_a_missing_binary() {
    let repo = repo_with_antigravity(None);
    run_command(&repo, "install-hooks");
    let command = installed_command(&read_hooks(&repo), "PreToolUse");
    let (program, rest) = command.split_once(" checkpoint ").unwrap();
    for (broken, context) in [
        (
            format!("{program}-gone checkpoint {rest}"),
            "missing binary",
        ),
        (
            command.replacen("git-ai", "git-ai-gone", 1),
            "missing folder",
        ),
    ] {
        assert_silent_success(&run_as_antigravity(&repo, &broken, "{}"), context);
    }
}

/// The shell must find the program even when its folder needs quoting.
#[test]
fn test_installed_command_finds_a_binary_in_a_folder_with_spaces() {
    let repo = repo_with_antigravity(None);
    let bin_dir = repo.test_home_path().join("my tools (x)");
    fs::create_dir_all(&bin_dir).unwrap();
    let binary = bin_dir.join(get_binary_path().file_name().unwrap());
    fs::copy(get_binary_path(), &binary).unwrap();
    let template = repo.git_ai_command_without_pre_sync_for_test(&[], &[]);
    let mut install = Command::new(&binary);
    install.arg("install-hooks").current_dir(repo.path());
    copy_env(&template, &mut install);
    assert!(install.output().unwrap().status.success());

    let command = installed_command(&read_hooks(&repo), "PreToolUse");
    assert!(command.contains("tools"), "{command}");
    let (program, _) = command.split_once(" checkpoint ").unwrap();
    let output = run_as_antigravity(&repo, &format!("{program} --version"), "");
    // Not just any output: a binary that sees a cut-off name acts as plain `git`.
    let direct = Command::new(&binary).arg("--version").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(!output.stdout.is_empty());
    assert_eq!(output.stdout, direct.stdout);
}

/// Antigravity blocks the edit when a hook overruns its 30 s timeout, and the
/// shell guard can't stop a hang. The hook must give up by itself.
#[test]
fn test_hook_gives_up_well_inside_its_timeout() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    // The first launch of a fresh build can be slow (macOS scans it); don't time that.
    run_command(&repo, "--version");
    let started = Instant::now();
    let mut child = repo
        .git_ai_command_without_pre_sync_for_test(
            &["checkpoint", "antigravity", "--hook-input", "stdin"],
            &[],
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep stdin open and silent: the hook can never finish reading its input.
    let held_open = child.stdin.take();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if started.elapsed() > Duration::from_secs(20) {
            child.kill().unwrap();
            panic!("the hook hung");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    drop(held_open);
    assert!(status.success());
}
