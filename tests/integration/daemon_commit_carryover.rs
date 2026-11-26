use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use git_ai::authorship::authorship_log_serialization::AuthorshipLog;
use git_ai::daemon::DaemonConfig;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::time::Instant;
use std::time::{Duration, SystemTime};

/// A real Git commit remains inside its pre-commit hook while a later
/// same-family checkpoint enters the Trace2-driven daemon. The hook has not
/// written HEAD; the later edit must never be attached to that first commit.
#[cfg(unix)]
#[test]
fn long_pre_commit_hook_keeps_later_checkpoint_off_earlier_commit() {
    let repo = TestRepo::new_dedicated_daemon();
    fs::write(repo.path().join("first.txt"), "base\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "first.txt"])
        .unwrap();
    repo.stage_all_and_commit("base").unwrap();
    repo.filename("first.txt")
        .assert_committed_lines(crate::lines!["base".human()]);

    fs::write(repo.path().join("first.txt"), "base\nfirst-ai\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "first.txt"])
        .unwrap();
    repo.git(&["add", "first.txt"]).unwrap();

    let hook = repo.path().join(".git/hooks/pre-commit");
    let ready = repo.path().join(".git/hook-ready");
    let release = repo.path().join(".git/hook-release");
    fs::write(
        &hook,
        "#!/bin/sh\ntouch .git/hook-ready\ni=0\nwhile test ! -f .git/hook-release && test \"$i\" -lt 200; do\n  sleep 0.05\n  i=$((i + 1))\ndone\ntest -f .git/hook-release\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let status = |repo: &TestRepo| -> (u64, u64) {
        let output = repo
            .git_ai_command_without_pre_sync_for_test(&["bg", "status"], &[])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "bg status failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        (
            value["daemon"]["causal_grace_expirations"]
                .as_u64()
                .unwrap(),
            value["daemon"]["causal_fence_hard_cap_releases"]
                .as_u64()
                .unwrap(),
        )
    };
    let releases_before = status(&repo);
    let mut commit =
        repo.git_command_without_test_sync_for_test(&["commit", "-m", "first while hook waits"]);
    let mut child = commit
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(5);
    while !ready.exists() && Instant::now() < deadline {
        assert!(
            child.try_wait().unwrap().is_none(),
            "commit exited before hook marker"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready.exists(), "real Git never entered the pre-commit hook");

    // Production grace is one second. The release marker keeps the hook open
    // even on a slow runner; the ten-second hook bound prevents a stuck test.
    std::thread::sleep(Duration::from_millis(1200));
    assert!(
        child.try_wait().unwrap().is_none(),
        "hook ended before grace elapsed"
    );
    // The index still has only first-ai; a later worktree edit to that same
    // file makes an accidental checkpoint-to-first-commit join observable.
    fs::write(repo.path().join("first.txt"), "base\nfirst-ai\nlater-ai\n").unwrap();
    // Give the later checkpoint a distinct identity, so its presence on the
    // earlier commit is detectable even if the unstaged line is omitted.
    let later_hook_input = serde_json::json!({
        "session_id": "task17f-later-session",
        "cwd": repo.canonical_path().to_string_lossy(),
        "hook_event_name": "PostToolUse",
        "tool_name": "apply_patch",
        "tool_use_id": "task17f-later-edit",
        "model": "test-model",
        "tool_input": {
            "patch": format!("*** Update File: {}\n", repo.path().join("first.txt").display())
        }
    })
    .to_string();
    let mut checkpoint = repo.git_ai_command_without_pre_sync_for_test(
        &["checkpoint", "codex", "--hook-input", &later_hook_input],
        &[],
    );
    let mut checkpoint_child = checkpoint
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let checkpoint_deadline = Instant::now() + Duration::from_secs(3);
    let checkpoint_completed = loop {
        if checkpoint_child.try_wait().unwrap().is_some() {
            break true;
        }
        if Instant::now() >= checkpoint_deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let commit_still_in_hook = child.try_wait().unwrap().is_none();
    let held_for = started.elapsed();
    fs::write(release, b"release\n").unwrap();
    if !checkpoint_completed {
        checkpoint_child.kill().unwrap();
    }
    let checkpoint_output = checkpoint_child.wait_with_output().unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        checkpoint_completed,
        "checkpoint did not finish during the open hook"
    );
    assert!(
        checkpoint_output.status.success(),
        "checkpoint failed: {}",
        String::from_utf8_lossy(&checkpoint_output.stderr)
    );
    assert!(
        commit_still_in_hook,
        "checkpoint ran after the first commit"
    );
    assert!(
        output.status.success(),
        "commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first_sha = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_string();
    repo.sync_daemon();
    let first_note = repo.read_authorship_note(&first_sha).expect("first note");
    let first_log = AuthorshipLog::deserialize_from_string(&first_note).unwrap();
    assert!(
        first_log
            .metadata
            .sessions
            .values()
            .all(|session| session.agent_id.tool != "codex")
            && first_log
                .metadata
                .prompts
                .values()
                .all(|prompt| prompt.agent_id.tool != "codex"),
        "later checkpoint identity attached to earlier commit"
    );
    assert!(
        first_log
            .attestations
            .iter()
            .filter(|a| a.file_path == "first.txt")
            .flat_map(|a| &a.entries)
            .flat_map(|entry| &entry.line_ranges)
            .all(|range| !range.contains(3)),
        "later line attached to earlier commit"
    );
    repo.filename("first.txt")
        .assert_committed_lines(crate::lines!["base".human(), "first-ai".ai()]);

    repo.git(&["add", "first.txt"]).unwrap();
    let second = repo.commit("later checkpoint commit").unwrap();
    assert_ne!(first_sha, second.commit_sha);
    let later_entries: Vec<_> = second
        .authorship_log
        .attestations
        .iter()
        .filter(|a| a.file_path == "first.txt")
        .flat_map(|a| &a.entries)
        .filter(|entry| entry.line_ranges.iter().any(|range| range.contains(3)))
        .collect();
    for entry in &later_entries {
        let key = entry.hash.split("::").next().unwrap_or(&entry.hash);
        let agent = second
            .authorship_log
            .metadata
            .sessions
            .get(key)
            .map(|record| &record.agent_id)
            .or_else(|| {
                second
                    .authorship_log
                    .metadata
                    .prompts
                    .get(&entry.hash)
                    .map(|record| &record.agent_id)
            });
        assert_eq!(
            agent.map(|id| id.tool.as_str()),
            Some("codex"),
            "line 3 was attributed to an unrelated checkpoint"
        );
    }
    if later_entries.is_empty() {
        // No line-3 attestation means its provenance is unknown, which is an
        // accepted outcome of an edit crossing an unfinished commit.
        repo.filename("first.txt")
            .assert_committed_lines(crate::lines![
                "base".human(),
                "first-ai".ai(),
                "later-ai".unattributed_human()
            ]);
    } else {
        repo.filename("first.txt")
            .assert_committed_lines(crate::lines![
                "base".human(),
                "first-ai".ai(),
                "later-ai".ai()
            ]);
    }
    let releases_after = status(&repo);
    eprintln!(
        "long hook held {:?}; local fence releases {:?} -> {:?}",
        held_for, releases_before, releases_after
    );
    assert!(held_for >= Duration::from_millis(1200));
    assert_eq!(
        releases_after, releases_before,
        "an unwritten pre-commit root must not release a fence"
    );
}

#[test]
fn test_daemon_commit_uses_immutable_commit_content_not_next_worktree_edit() {
    let repo = TestRepo::new_dedicated_daemon();
    let mut file = repo.filename("race.txt");
    let file_path = repo.path().join("race.txt");

    fs::write(&file_path, "base\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "race.txt"])
        .unwrap();
    repo.stage_all_and_commit("base").unwrap();
    file.assert_committed_lines(crate::lines!["base".human()]);

    repo.git_ai(&["checkpoint", "human", "race.txt"]).unwrap();
    fs::write(&file_path, "base\nsecond-ai\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "race.txt"]).unwrap();
    repo.git_og(&["add", "race.txt"]).unwrap();

    let trace_target = DaemonConfig::trace2_event_target_for_path(&repo.daemon_trace_socket_path());
    repo.git_og_with_env(
        &["commit", "-m", "add ai line"],
        &[
            ("GIT_TRACE2_EVENT", trace_target.as_str()),
            ("GIT_TRACE2_EVENT_NESTING", "0"),
        ],
    )
    .unwrap();

    fs::write(&file_path, "base\nnext-operation-line\n").unwrap();
    let backdated_mtime = filetime::FileTime::from_system_time(
        SystemTime::now()
            .checked_sub(Duration::from_secs(60))
            .unwrap(),
    );
    filetime::set_file_mtime(&file_path, backdated_mtime).unwrap();

    let committed_content = repo.git_og(&["show", "HEAD:race.txt"]).unwrap();
    assert_eq!(
        committed_content, "base\nsecond-ai\n",
        "precondition: HEAD contains the AI line before daemon processing catches up"
    );
    assert_eq!(
        fs::read_to_string(&file_path).unwrap(),
        "base\nnext-operation-line\n",
        "precondition: worktree has already advanced to the next operation"
    );

    let commit_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let note = repo
        .read_authorship_note(&commit_sha)
        .expect("commit should have an authorship note");
    let log = AuthorshipLog::deserialize_from_string(&note).expect("parse authorship note");
    let race_attestation = log
        .attestations
        .iter()
        .find(|attestation| attestation.file_path == "race.txt")
        .expect("race.txt should have attestations");
    let ai_entry_for_line_2 = race_attestation.entries.iter().any(|entry| {
        let author_id = entry.hash.split("::").next().unwrap_or(&entry.hash);
        let has_line_2 = entry.line_ranges.iter().any(|range| range.contains(2));
        has_line_2
            && (log.metadata.sessions.contains_key(author_id)
                || log.metadata.prompts.contains_key(&entry.hash))
    });
    assert!(
        ai_entry_for_line_2,
        "committed line 2 should retain AI attribution in the immutable commit note: {:?}",
        race_attestation.entries
    );
}

#[test]
fn test_checkpointed_carryover_survives_uncheckpointed_append() {
    let repo = TestRepo::new_dedicated_daemon();
    let mut file = repo.filename("test.txt");
    let file_path = repo.path().join("test.txt");

    fn content_through(last: u32) -> String {
        (1..=last)
            .map(|line| format!("line {line}\n"))
            .collect::<String>()
    }

    fs::write(&file_path, content_through(10)).unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "test.txt"]).unwrap();
    repo.git(&["add", "test.txt"]).unwrap();

    fs::write(&file_path, content_through(15)).unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "test.txt"]).unwrap();

    fs::write(&file_path, content_through(20)).unwrap();
    repo.commit("commit staged first ten").unwrap();
    file.assert_committed_lines(
        (1..=10)
            .map(|line| format!("line {line}").ai())
            .collect::<Vec<_>>(),
    );

    repo.stage_all_and_commit("commit remaining lines").unwrap();
    let mut expected = (1..=15)
        .map(|line| format!("line {line}").ai())
        .collect::<Vec<_>>();
    expected.extend((16..=18).map(|line| format!("line {line}").ai()));
    expected.extend((19..=20).map(|line| format!("line {line}").human()));
    file.assert_lines_and_blame(expected);
}

#[test]
fn test_autocrlf_worktree_preserves_ai_attribution_after_commit() {
    let repo = TestRepo::new();
    repo.git_og(&["config", "core.autocrlf", "true"]).unwrap();

    let file_path = repo.path().join("s.dart");
    let mut file = repo.filename("s.dart");
    fs::write(
        &file_path,
        "class A {\n  void a() {}\n  void b() {}\n  void c() {}\n}\n",
    )
    .unwrap();
    repo.stage_all_and_commit("baseline").unwrap();
    file.assert_committed_lines(crate::lines![
        "class A {".unattributed_human(),
        "  void a() {}".unattributed_human(),
        "  void b() {}".unattributed_human(),
        "  void c() {}".unattributed_human(),
        "}".unattributed_human(),
    ]);

    fs::write(
        &file_path,
        "class A {\r\n  void a() {}\r\n  void b() {}\r\n  void c() {}\r\n  void ai1() {}\r\n  void ai2() {}\r\n  void ai3() {}\r\n}\r\n",
    )
    .unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "s.dart"]).unwrap();
    repo.stage_all_and_commit("ai adds three methods").unwrap();

    file.assert_committed_lines(crate::lines![
        "class A {".unattributed_human(),
        "  void a() {}".unattributed_human(),
        "  void b() {}".unattributed_human(),
        "  void c() {}".unattributed_human(),
        "  void ai1() {}".ai(),
        "  void ai2() {}".ai(),
        "  void ai3() {}".ai(),
        "}".unattributed_human(),
    ]);

    let stats = repo.stats().unwrap();
    assert_eq!(stats.ai_additions, 3);
    assert_eq!(stats.ai_accepted, 3);
    assert_eq!(stats.unknown_additions, 0);
}
