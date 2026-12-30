use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::{TestRepo, real_git_executable};
use serde_json::json;
use std::fs;
use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn test_effective_ignore_patterns_internal_command_json() {
    let repo = TestRepo::new();

    fs::write(
        repo.path().join(".gitattributes"),
        "generated/** linguist-generated=true\n",
    )
    .expect("should write .gitattributes");
    fs::write(repo.path().join(".git-ai-ignore"), "custom/**\n")
        .expect("should write .git-ai-ignore");
    fs::write(repo.path().join("README.md"), "# repo\n").expect("should write README");
    repo.stage_all_and_commit("initial")
        .expect("initial commit");

    let request = json!({
        "user_patterns": ["user/**", "generated/**"],
        "extra_patterns": ["extra/**", "custom/**"]
    })
    .to_string();

    let output = repo
        .git_ai(&["effective-ignore-patterns", "--json", &request])
        .expect("internal command should succeed");
    let parsed: serde_json::Value = serde_json::from_str(output.trim()).expect("valid JSON output");

    let patterns = parsed["patterns"]
        .as_array()
        .expect("patterns should be an array")
        .iter()
        .map(|v| v.as_str().expect("pattern should be a string"))
        .collect::<Vec<_>>();

    assert!(patterns.contains(&"*.lock"));
    assert!(patterns.contains(&"generated/**"));
    assert!(patterns.contains(&"custom/**"));
    assert!(patterns.contains(&"extra/**"));
    assert!(patterns.contains(&"user/**"));

    let generated_count = patterns
        .iter()
        .filter(|pattern| **pattern == "generated/**")
        .count();
    assert_eq!(generated_count, 1);
}

#[test]
fn test_blame_analysis_internal_command_json() {
    let repo = TestRepo::new();

    fs::write(repo.path().join("analysis.txt"), "line1\nline2\nline3\n")
        .expect("should write analysis file");
    repo.stage_all_and_commit("initial")
        .expect("initial commit");

    let request = json!({
        "file_path": "analysis.txt",
        "options": {
            "line_ranges": [[2, 3]],
            "return_human_authors_as_human": true,
            "split_hunks_by_ai_author": false
        }
    })
    .to_string();

    let output = repo
        .git_ai(&["blame-analysis", "--json", &request])
        .expect("internal command should succeed");
    let parsed: serde_json::Value = serde_json::from_str(output.trim()).expect("valid JSON output");

    let line_authors = parsed["line_authors"]
        .as_object()
        .expect("line_authors should be an object");
    assert_eq!(line_authors.len(), 2);
    assert_eq!(
        line_authors.get("2").and_then(|v| v.as_str()),
        Some("human")
    );
    assert_eq!(
        line_authors.get("3").and_then(|v| v.as_str()),
        Some("human")
    );

    assert!(
        parsed["prompt_records"]
            .as_object()
            .expect("prompt_records should be object")
            .is_empty()
    );
    assert!(
        !parsed["blame_hunks"]
            .as_array()
            .expect("blame_hunks should be array")
            .is_empty()
    );
}

#[test]
fn test_internal_machine_commands_emit_json_errors() {
    let repo = TestRepo::new();

    let err = repo
        .git_ai(&["effective-ignore-patterns"])
        .expect_err("missing --json payload should fail");

    let parsed: serde_json::Value = serde_json::from_str(err.trim()).expect("error should be JSON");
    assert!(parsed["error"].as_str().is_some());
}

#[test]
fn test_fetch_and_push_authorship_notes_internal_commands_json() {
    let (mirror, _upstream) = TestRepo::new_with_remote();

    fs::write(mirror.path().join("sync.txt"), "sync authorship notes\n")
        .expect("should write sync file");
    mirror
        .stage_all_and_commit("create note source")
        .expect("commit should succeed");

    let request = json!({
        "remote_name": "origin"
    })
    .to_string();

    let fetch_before = mirror
        .git_ai(&["fetch-authorship-notes", "--json", &request])
        .expect("fetch command should succeed");
    let fetch_before_json: serde_json::Value =
        serde_json::from_str(fetch_before.trim()).expect("fetch output should be JSON");
    assert_eq!(fetch_before_json["notes_existence"], "not_found");

    let push_output = mirror
        .git_ai(&["push-authorship-notes", "--json", &request])
        .expect("push command should succeed");
    let push_json: serde_json::Value =
        serde_json::from_str(push_output.trim()).expect("push output should be JSON");
    assert_eq!(push_json["ok"], true);

    let fetch_after = mirror
        .git_ai(&["fetch_authorship_notes", "--json", &request])
        .expect("fetch alias command should succeed");
    let fetch_after_json: serde_json::Value =
        serde_json::from_str(fetch_after.trim()).expect("fetch output should be JSON");
    assert_eq!(fetch_after_json["notes_existence"], "found");
}

#[test]
fn test_fetch_authorship_notes_fails_when_local_notes_ref_cannot_update() {
    let (mirror, _upstream) = TestRepo::new_with_remote();

    fs::write(mirror.path().join("locked-notes.txt"), "locked notes\n")
        .expect("should write locked notes file");
    let commit = mirror
        .stage_all_and_commit("create remote note source")
        .expect("commit should succeed");

    mirror
        .git_og(&["push", "-u", "origin", "HEAD"])
        .expect("branch push should succeed");
    mirror
        .git_og(&["push", "origin", "refs/notes/ai"])
        .expect("notes push should succeed");

    mirror
        .git_og(&["update-ref", "-d", "refs/notes/ai"])
        .expect("local note ref should be removable");
    assert!(
        mirror.read_authorship_note(&commit.commit_sha).is_none(),
        "local note should be absent before fetch"
    );

    let notes_dir = mirror.path().join(".git/refs/notes");
    fs::create_dir_all(&notes_dir).expect("notes dir should be creatable");
    fs::write(notes_dir.join("ai.lock"), "stale lock\n").expect("notes lock should be writable");

    let request = json!({
        "remote_name": "origin"
    })
    .to_string();
    let err = mirror
        .git_ai(&["fetch-authorship-notes", "--json", &request])
        .expect_err("fetch should fail when refs/notes/ai cannot be updated");
    let parsed: serde_json::Value = serde_json::from_str(err.trim()).expect("error should be JSON");
    let error = parsed["error"].as_str().expect("error should be a string");
    assert!(
        error.contains("fetch_authorship_notes failed"),
        "unexpected error output: {}",
        err
    );
}

/// Helper to run a raw git command with stdin piped, returning trimmed stdout.
fn git_plumbing(repo_path: &std::path::Path, args: &[&str], stdin_data: Option<&[u8]>) -> String {
    let git = real_git_executable();
    let mut cmd = Command::new(git);
    cmd.arg("-C")
        .arg(repo_path)
        .arg("-c")
        .arg("core.hooksPath=/dev/null")
        .arg("-c")
        .arg("user.name=Test")
        .arg("-c")
        .arg("user.email=test@test.com")
        .args(args);
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("failed to spawn git plumbing command");

    if let Some(data) = stdin_data {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(data)
            .expect("failed to write stdin");
    }

    let output = child.wait_with_output().expect("failed to wait for git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("non-utf8 git output")
        .trim()
        .to_string()
}

/// Reproduces a bug where `git notes merge -s ours` crashes with:
///   Assertion failed: (is_null_oid(&mp->remote)), function diff_tree_remote,
///   file notes-merge.c, line 170.
///
/// This happens when the remote notes tree has mixed fanout — both a flat blob
/// entry (e.g. `aabbccdd…`) AND a subtree entry (e.g. `aa/bbccdd…`) for the
/// same annotated object. The fallback merge should handle this gracefully and
/// the push should succeed.
#[test]
fn test_push_authorship_notes_survives_corrupted_remote_notes_tree() {
    let (mirror, upstream) = TestRepo::new_with_remote();

    // 1. Create a commit on mirror and push it
    fs::write(mirror.path().join("test.txt"), "hello\n").expect("write file");
    let commit = mirror
        .stage_all_and_commit("initial commit")
        .expect("commit should succeed");
    mirror
        .git_og(&["push", "origin", "main"])
        .expect("setup branch push should succeed");
    let commit_sha = commit.commit_sha;

    // 2. Create a corrupted notes tree on upstream with NO common merge base
    //    relative to the mirror's local notes ref. This is the key condition that
    //    triggers the assertion in git's notes-merge.c: when there's no merge base,
    //    git uses an empty tree as the base, and the diff against the corrupted remote
    //    tree encounters the same annotated object twice (once flat, once fanout).
    let prefix = &commit_sha[..2];
    let rest = &commit_sha[2..];

    // Create a note blob on upstream (independent of mirror's notes)
    let note_blob = git_plumbing(
        upstream.path(),
        &["hash-object", "-w", "--stdin"],
        Some(br#"{"author":"remote"}"#),
    );

    // Build inner tree (fanout: prefix/rest -> blob)
    let inner_tree_input = format!("100644 blob {}\t{}\n", note_blob, rest);
    let inner_tree = git_plumbing(
        upstream.path(),
        &["mktree"],
        Some(inner_tree_input.as_bytes()),
    );

    // Build mixed tree: flat entry + subtree entry for same commit
    let mixed_tree_input = format!(
        "100644 blob {}\t{}\n040000 tree {}\t{}\n",
        note_blob, commit_sha, inner_tree, prefix
    );
    let mixed_tree = git_plumbing(
        upstream.path(),
        &["mktree"],
        Some(mixed_tree_input.as_bytes()),
    );

    // Create a root commit (NO parent) — this ensures no common merge base
    // with the mirror's notes ref, which is what triggers the assertion.
    let corrupted_commit = git_plumbing(
        upstream.path(),
        &[
            "commit-tree",
            &mixed_tree,
            "-m",
            "corrupted notes tree (orphan)",
        ],
        None,
    );
    git_plumbing(
        upstream.path(),
        &["update-ref", "refs/notes/ai", &corrupted_commit],
        None,
    );

    // 4. Add a new local note on mirror (so local and remote have diverged).
    //    The git-ai commit hook automatically creates notes, so just making
    //    a new commit is sufficient.
    fs::write(mirror.path().join("test2.txt"), "world\n").expect("write file2");
    let commit2 = mirror
        .stage_all_and_commit("second commit")
        .expect("second commit should succeed");

    // 5. Push authorship notes — this triggers fetch + merge + push.
    //    Without the fallback fix, the merge crashes and the push fails
    //    with "non-fast-forward".
    let request = json!({"remote_name": "origin"}).to_string();
    let push_output = mirror
        .git_ai(&["push-authorship-notes", "--json", &request])
        .expect("push-authorship-notes should succeed despite corrupted remote tree");
    let push_json: serde_json::Value =
        serde_json::from_str(push_output.trim()).expect("push output should be JSON");
    assert_eq!(
        push_json["ok"],
        true,
        "push should succeed via fallback merge, got: {}",
        push_output.trim()
    );

    // 6. Verify both notes are present on upstream after push
    let notes_list = git_plumbing(upstream.path(), &["notes", "--ref=ai", "list"], None);
    assert!(
        notes_list.contains(&commit_sha),
        "upstream should have note for first commit"
    );
    assert!(
        notes_list.contains(&commit2.commit_sha),
        "upstream should have note for second commit"
    );
}

/// Publish the other clone's notes either immediately or to a staging ref
/// for the update hook. Return the three commits whose notes must survive.
fn setup_concurrent_notes_pusher(
    mirror: &TestRepo,
    upstream: &TestRepo,
    notes_push_refspec: &str,
) -> [String; 3] {
    let mut first = mirror.filename("a.txt");
    first.set_contents(vec!["a".ai()]);
    let initial = mirror.stage_all_and_commit("first commit").unwrap();
    first.assert_committed_lines(vec!["a".ai()]);
    mirror
        .git_og(&["push", "origin", "main"])
        .expect("setup branch push should succeed");

    // Ensure mirror's initial notes are present on upstream. The preceding
    // branch push can already push authorship notes through the normal push
    // path, so set the bare fixture ref directly instead of racing remote
    // receive policy during test setup.
    git_plumbing(
        upstream.path(),
        &[
            "fetch",
            mirror.path().to_str().unwrap(),
            "+refs/notes/ai:refs/notes/ai",
        ],
        None,
    );

    // A second clone simulates the concurrent pusher. Its committer identity
    // comes from git_plumbing's -c flags, so no repo config is needed.
    let clone2 = tempfile::tempdir().expect("create second clone");
    let clone2_path = clone2.path();
    git_plumbing(
        mirror.path(),
        &[
            "clone",
            upstream.path().to_str().unwrap(),
            clone2_path.to_str().unwrap(),
        ],
        None,
    );
    git_plumbing(
        clone2_path,
        &["fetch", "origin", "+refs/notes/ai:refs/notes/ai"],
        None,
    );

    // The clone makes a commit, annotates it on top of the fetched remote
    // notes, and pushes that notes tip to `notes_push_refspec` on upstream.
    fs::write(clone2_path.join("b.txt"), "b\n").expect("write b");
    git_plumbing(clone2_path, &["add", "b.txt"], None);
    git_plumbing(clone2_path, &["commit", "-m", "other commit"], None);
    let other_sha = git_plumbing(clone2_path, &["rev-parse", "HEAD"], None);
    git_plumbing(
        clone2_path,
        &[
            "notes",
            "--ref=ai",
            "add",
            "-m",
            r#"{"author":"other"}"#,
            &other_sha,
        ],
        None,
    );
    git_plumbing(clone2_path, &["push", "origin", notes_push_refspec], None);

    let mut last = mirror.filename("c.txt");
    last.set_contents(vec!["c".ai()]);
    let local = mirror.stage_all_and_commit("mirror commit").unwrap();
    last.assert_committed_lines(vec!["c".ai()]);
    [initial.commit_sha, other_sha, local.commit_sha]
}

fn assert_upstream_notes(upstream: &TestRepo, commits: [String; 3]) {
    let notes = git_plumbing(upstream.path(), &["notes", "--ref=ai", "list"], None);
    for sha in commits {
        assert!(
            notes.lines().any(|line| line
                .split_once(' ')
                .is_some_and(|(_, target)| target == sha)),
            "missing note for {sha} in {notes}"
        );
    }
}

/// Notes already on the remote are merged by the first pre-push fetch.
#[test]
fn test_push_authorship_notes_merges_existing_remote_notes() {
    let (mirror, upstream) = TestRepo::new_with_remote();
    let commits = setup_concurrent_notes_pusher(&mirror, &upstream, "refs/notes/ai:refs/notes/ai");

    let (result, transport) = push_notes_with_trace(&mirror);
    let output = result.expect("push should succeed on the first attempt");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output).unwrap()["ok"],
        true
    );
    assert_eq!(transport, ["fetch", "push"]);
    assert_upstream_notes(&upstream, commits);
}

/// Publish the staged notes from an update hook, after receive-pack has
/// advertised its refs. The old value also covers a ref that didn't exist.
#[cfg(unix)]
fn advance_notes_during_update(upstream: &TestRepo) {
    use std::os::unix::fs::PermissionsExt;

    let hook = upstream.path().join("hooks/update");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        r#"#!/bin/sh
if [ "$1" = "refs/notes/ai" ] && [ ! -f mid-push-race-done ]; then
    git update-ref refs/notes/ai refs/notes/pending-ai "$2" && : > mid-push-race-done
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Advance the advertised notes tip just before receive-pack commits the
/// update. The first push must lose the compare-and-swap on the server.
#[cfg(unix)]
#[test]
fn test_push_authorship_notes_retries_when_remote_notes_advance_mid_push() {
    let (mirror, upstream) = TestRepo::new_with_remote();
    let commits =
        setup_concurrent_notes_pusher(&mirror, &upstream, "refs/notes/ai:refs/notes/pending-ai");
    advance_notes_during_update(&upstream);

    let (result, transport) = push_notes_with_trace(&mirror);
    assert!(
        upstream.path().join("mid-push-race-done").exists(),
        "update hook should have advanced refs/notes/ai mid-push"
    );
    let output = result.expect("push should recover from the remote rejection");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&output).unwrap()["ok"],
        true
    );
    assert_eq!(transport, ["fetch", "push", "fetch", "push"]);
    assert_upstream_notes(&upstream, commits);
}

/// The first two writers can both see a remote without a notes ref. The
/// server then reports that the ref already exists, without an actual OID.
#[cfg(unix)]
#[test]
fn test_push_authorship_notes_retries_when_remote_notes_are_created_mid_push() {
    let (mirror, upstream) = TestRepo::new_with_remote();
    let local = add_note(&mirror, "ai", "local");
    let other = add_note(&upstream, "pending-ai", "other");
    advance_notes_during_update(&upstream);

    let (result, transport) = push_notes_with_trace(&mirror);
    assert!(
        upstream.path().join("mid-push-race-done").exists(),
        "update hook should have created refs/notes/ai mid-push"
    );
    result.expect("push should recover from the concurrent creation");
    assert_eq!(transport, ["fetch", "push", "fetch", "push"]);

    let notes = git_plumbing(upstream.path(), &["notes", "--ref=ai", "list"], None);
    for entry in [local, other] {
        assert!(
            notes.lines().any(|line| line == entry),
            "missing {entry} in {notes}"
        );
    }
}

/// Older Git versions put the reason in a remote diagnostic, which the
/// client colors even without a terminal if the user forces it.
#[cfg(unix)]
#[test]
fn test_push_authorship_notes_retries_with_forced_color() {
    let (mirror, upstream) = TestRepo::new_with_remote();
    add_note(&mirror, "ai", "local");
    add_note(&upstream, "pending-ai", "other");
    advance_notes_during_update(&upstream);
    mirror
        .git_og(&["config", "color.remote", "always"])
        .unwrap();

    let (result, transport) = push_notes_with_trace(&mirror);
    result.expect("push should recover from the concurrent creation");
    assert_eq!(transport, ["fetch", "push", "fetch", "push"]);
}

/// Return the exact "<note blob> <annotated object>" entry expected on the remote.
fn add_note(repo: &TestRepo, notes_ref: &str, text: &str) -> String {
    let object = git_plumbing(
        repo.path(),
        &["hash-object", "-w", "--stdin"],
        Some(text.as_bytes()),
    );
    git_plumbing(
        repo.path(),
        &["notes", "--ref", notes_ref, "add", "-m", text, &object],
        None,
    );
    let blob = git_plumbing(
        repo.path(),
        &["notes", "--ref", notes_ref, "list", &object],
        None,
    );
    format!("{blob} {object}")
}

fn push_notes_with_trace(mirror: &TestRepo) -> (Result<String, String>, Vec<String>) {
    let log = mirror.test_home_path().join("notes-spawns.log");
    let request = json!({"remote_name": "origin"}).to_string();
    let result = mirror.git_ai_with_env(
        &["push-authorship-notes", "--json", &request],
        &[("GIT_AI_SPAWN_LOG", log.to_str().unwrap())],
    );
    let transport = fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter(|cmd| matches!(*cmd, "fetch" | "push"))
        .map(str::to_owned)
        .collect();
    (result, transport)
}

#[test]
fn test_push_authorship_notes_retries_after_fetch_first() {
    let (mirror, upstream) = TestRepo::new_with_remote();

    // Build two independent notes commits on a shared base. Keep the competing
    // tip out of the mirror so Git reports "fetch first" on the first push.
    let base = add_note(&mirror, "ai", "shared");
    mirror.git_og(&["push", "origin", "refs/notes/ai"]).unwrap();
    let local = add_note(&mirror, "ai", "local");
    upstream
        .git_og(&["update-ref", "refs/notes/other", "refs/notes/ai"])
        .unwrap();
    let other = add_note(&upstream, "other", "other");

    // Git passes the bare repo path as the final argument. Publish the other
    // tip after our fetch, just before receive-pack advertises it. Setting the
    // same tip again on the retry is a no-op.
    let receive_pack = r#"publish() {
        git -C "$1" update-ref refs/notes/ai refs/notes/other &&
        exec git receive-pack "$1"
    }; publish"#;
    mirror
        .git_og(&["config", "remote.origin.receivepack", receive_pack])
        .unwrap();

    let (result, transport) = push_notes_with_trace(&mirror);
    result.expect("push should recover from the stale notes tip");
    assert_eq!(transport, ["fetch", "push", "fetch", "push"]);

    let notes = git_plumbing(upstream.path(), &["notes", "--ref=ai", "list"], None);
    for entry in [base, local, other] {
        assert!(
            notes.lines().any(|line| line == entry),
            "missing {entry} in {notes}"
        );
    }
    upstream
        .git_og(&[
            "merge-base",
            "--is-ancestor",
            "refs/notes/other",
            "refs/notes/ai",
        ])
        .unwrap();
}

#[test]
fn test_push_authorship_notes_bounds_repeated_fetch_first_rejections() {
    let (mirror, upstream) = TestRepo::new_with_remote();
    add_note(&mirror, "ai", "local");
    add_note(&upstream, "ai", "other");

    // Annotate the previous notes tip to advance the remote on every push.
    let receive_pack = r#"advance() {
        git -C "$1" -c user.name=Test -c user.email=test@example.org notes --ref=ai add -m other refs/notes/ai &&
        exec git receive-pack "$1"
    }; advance"#;
    mirror
        .git_og(&["config", "remote.origin.receivepack", receive_pack])
        .unwrap();

    let (result, transport) = push_notes_with_trace(&mirror);
    let error = result.expect_err("the remote kept moving");
    assert!(error.contains("fetch first"), "{error}");
    assert_eq!(
        transport,
        ["fetch", "push", "fetch", "push", "fetch", "push"]
    );
}

#[test]
fn test_push_authorship_notes_does_not_retry_policy_rejection() {
    let (mirror, upstream) = TestRepo::new_with_remote();
    add_note(&mirror, "ai", "local");
    upstream
        .git_og(&["config", "receive.hideRefs", "refs/notes/ai"])
        .unwrap();

    let (result, transport) = push_notes_with_trace(&mirror);
    let error = result.expect_err("the remote forbids updating this ref");
    assert!(error.contains("deny updating a hidden ref"), "{error}");
    assert_eq!(transport, ["fetch", "push"]);
}

fn set_push_urls(mirror: &TestRepo, urls: [&std::path::Path; 2]) {
    for url in urls {
        mirror
            .git_og(&[
                "config",
                "--add",
                "remote.origin.pushurl",
                url.to_str().unwrap(),
            ])
            .unwrap();
    }
}

#[test]
fn test_push_authorship_notes_does_not_retry_mixed_push_url_results() {
    let (mirror, upstream) = TestRepo::new_with_remote();
    let other = TestRepo::new_bare();
    add_note(&mirror, "ai", "local");
    add_note(&upstream, "ai", "shared");
    add_note(&other, "ai", "other");
    set_push_urls(&mirror, [upstream.path(), other.path()]);

    // Only the first URL is fetched. Repeating that fetch can't reconcile
    // the second URL, and the first one already accepted our update.
    let (result, transport) = push_notes_with_trace(&mirror);
    let error = result.expect_err("the second push URL has its own notes");
    assert!(error.contains("fetch first"), "{error}");
    assert_eq!(transport, ["fetch", "push"]);
}

/// Answer each push of the notes ref with the next line, through a
/// proc-receive hook. "ok" ends the exchange without updating the ref.
#[cfg(unix)]
fn push_notes_with_replies(replies: &str) -> (Result<String, String>, Vec<String>) {
    use std::os::unix::fs::PermissionsExt;

    let (mirror, upstream) = TestRepo::new_with_remote();
    add_note(&mirror, "ai", "local");
    add_note(&upstream, "ai", "other");
    upstream
        .git_og(&["config", "receive.procReceiveRefs", "refs/notes/ai"])
        .unwrap();
    fs::write(upstream.path().join("replies"), replies).unwrap();
    let hook = upstream.path().join("hooks/proc-receive");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(
        &hook,
        r#"#!/bin/sh
echo push >> pushes
reply=$(sed -n "$(($(wc -l < pushes)))p" replies)
printf '000eversion=1\n0000%04x%s0000' $((${#reply} + 4)) "$reply"
cat >/dev/null
"#,
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    push_notes_with_trace(&mirror)
}

/// JGit reports "failed to lock" both for a lost race and for permanent
/// failures.
#[cfg(unix)]
#[test]
fn test_push_authorship_notes_retries_failed_to_lock_once() {
    let (result, transport) = push_notes_with_replies(
        "ng refs/notes/ai failed to lock\nng refs/notes/ai failed to lock\nok refs/notes/ai\n",
    );
    let error = result.expect_err("the second lock failure should be final");
    assert!(error.contains("(failed to lock)"), "{error}");
    assert_eq!(transport, ["fetch", "push", "fetch", "push"]);
}

/// An earlier race must not use up the retry for "failed to lock".
#[cfg(unix)]
#[test]
fn test_push_authorship_notes_retries_failed_to_lock_after_a_race() {
    let (result, transport) = push_notes_with_replies(
        "ng refs/notes/ai fetch first\nng refs/notes/ai failed to lock\nok refs/notes/ai\n",
    );
    result.expect("the third push should be accepted");
    assert_eq!(
        transport,
        ["fetch", "push", "fetch", "push", "fetch", "push"]
    );
}

#[test]
fn test_push_authorship_notes_does_not_retry_a_fatal_second_push_url() {
    let (mirror, upstream) = TestRepo::new_with_remote();
    let other = TestRepo::new_bare();
    add_note(&mirror, "ai", "local");
    add_note(&upstream, "ai", "shared");
    add_note(&other, "ai", "other");
    let missing = mirror.path().join("missing.git");
    set_push_urls(&mirror, [other.path(), &missing]);

    // Only the first destination produces a porcelain status. The second
    // fails before it can advertise any refs.
    let (result, transport) = push_notes_with_trace(&mirror);
    let error = result.expect_err("the second push URL does not exist");
    assert!(
        error.contains("fetch first") && error.contains("fatal:"),
        "{error}"
    );
    assert_eq!(transport, ["fetch", "push"]);
}

#[test]
fn test_push_authorship_notes_stops_if_retry_fetch_fails() {
    let (mirror, upstream) = TestRepo::new_with_remote();
    add_note(&mirror, "ai", "local");
    add_note(&upstream, "ai", "other");
    mirror
        .git_og(&["config", "remote.origin.uploadpack", "false"])
        .unwrap();

    // The initial fetch is best effort. Once Git reports a stale tip, another
    // push without a successful refresh cannot resolve the rejection.
    let (result, transport) = push_notes_with_trace(&mirror);
    let error = result.expect_err("push needs the other writer's notes");
    assert!(error.contains("fetch first"), "{error}");
    assert_eq!(transport, ["fetch", "push", "fetch"]);
}
