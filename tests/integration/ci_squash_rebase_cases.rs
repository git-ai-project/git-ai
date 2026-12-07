use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use git_ai::authorship::authorship_log_serialization::AuthorshipLog;
use git_ai::git::notes_api::write_note;
use git_ai::git::repository as GitAiRepository;

fn direct_test_repo() -> TestRepo {
    TestRepo::new()
}

fn run_ci_local_merge(repo: &TestRepo, merge_sha: &str, head_sha: &str, base_sha: &str) -> String {
    repo.git_ai(&merge_args(merge_sha, head_sha, base_sha))
        .expect("ci local merge should succeed")
}

fn merge_args<'a>(merge_sha: &'a str, head_sha: &'a str, base_sha: &'a str) -> [&'a str; 15] {
    [
        "ci",
        "local",
        "merge",
        "--merge-commit-sha",
        merge_sha,
        "--base-ref",
        "main",
        "--head-ref",
        "feature",
        "--head-sha",
        head_sha,
        "--base-sha",
        base_sha,
        "--skip-fetch",
        "--skip-push",
    ]
}

fn merge_with_spawn_log(repo: &TestRepo, args: &[&str]) -> (String, String) {
    let log = tempfile::NamedTempFile::new().unwrap();
    let output = repo
        .git_ai_with_env(args, &[("GIT_AI_SPAWN_LOG", log.path().to_str().unwrap())])
        .unwrap();
    (output, std::fs::read_to_string(log.path()).unwrap())
}

fn assert_ci_rewrite_succeeded(output: &str) {
    assert!(
        output.contains("authorship rewritten successfully"),
        "expected ci local merge to rewrite authorship, got: {output}"
    );
}

fn authorship_files(repo: &TestRepo, commit_sha: &str) -> Vec<String> {
    let note = repo
        .read_authorship_note(commit_sha)
        .unwrap_or_else(|| panic!("expected authorship note for {commit_sha}"));
    AuthorshipLog::deserialize_from_string(&note)
        .expect("authorship note should deserialize")
        .attestations
        .iter()
        .map(|attestation| attestation.file_path.clone())
        .collect()
}

fn setup_main(repo: &TestRepo) -> String {
    let mut base = repo.filename("base.txt");
    base.set_contents(crate::lines!["base"]);
    let base_sha = repo.stage_all_and_commit("base").unwrap().commit_sha;
    repo.git(&["branch", "-M", "main"]).unwrap();
    base_sha
}

fn squash_feature_with_raw_git(repo: &TestRepo, message: &str) -> String {
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    repo.git_og(&["commit", "-m", message]).unwrap();
    repo.git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn test_ci_squash_merge_basic() {
    let repo = TestRepo::new();
    let base_sha = setup_main(&repo);

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    let mut feature = repo.filename("feature.js");
    feature.set_contents(crate::lines![
        "export function aiFeature() {".ai(),
        "  return 'ai code';".ai(),
        "}".ai()
    ]);
    let head_sha = repo
        .stage_all_and_commit("add ai feature")
        .unwrap()
        .commit_sha;

    let merge_sha = squash_feature_with_raw_git(&repo, "squash feature");
    let (output, spawns) =
        merge_with_spawn_log(&repo, &merge_args(&merge_sha, &head_sha, &base_sha));
    // The parent is already known when PR enumeration (rev-list) finishes.
    assert!(!spawns.contains("rev-list\nrev-parse\nls-tree\n"));
    assert_ci_rewrite_succeeded(&output);

    feature.assert_lines_and_blame(crate::lines![
        "export function aiFeature() {".ai(),
        "  return 'ai code';".ai(),
        "}".ai()
    ]);
}

#[test]
fn test_ci_local_shallow_landing_with_available_parents() {
    for squash in [true, false] {
        let repo = TestRepo::new();
        let stale = setup_main(&repo);
        repo.git_og(&["checkout", "-b", "feature"]).unwrap();
        let mut file = repo.filename("feature.txt");
        file.set_contents(crate::lines!["added".ai()]);
        let head = repo.stage_all_and_commit("feature").unwrap().commit_sha;
        file.assert_committed_lines(crate::lines!["added".ai()]);
        repo.git_og(&["checkout", "main"]).unwrap();
        repo.git_og(&["commit", "--allow-empty", "-m", "advance"])
            .unwrap();
        if squash {
            squash_feature_with_raw_git(&repo, "squash");
        } else {
            repo.git_og(&["merge", "--no-edit", "feature"]).unwrap();
        }
        let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
        if squash {
            let dir = tempfile::tempdir().unwrap();
            let dst = dir.path().to_str().unwrap();
            let url = url::Url::from_directory_path(repo.path()).unwrap();
            repo.git_og(&["clone", "--depth=1", url.as_str(), dst])
                .unwrap();
            // A same-repo fast-forward needs no parent or source history.
            let ff = repo
                .git_ai_command_without_pre_sync_for_test(
                    &merge_args(tip.trim(), tip.trim(), &stale),
                    &[],
                )
                .current_dir(dst)
                .output()
                .unwrap();
            assert!(ff.status.success());
            assert!(String::from_utf8_lossy(&ff.stdout).contains("skipped fast-forward"));
            repo.git_og(&[
                "-C",
                dst,
                "fetch",
                "origin",
                "feature",
                "refs/notes/ai:refs/notes/ai",
            ])
            .unwrap();
            let missing = repo
                .git_ai_command_without_pre_sync_for_test(
                    &merge_args(tip.trim(), &head, &stale),
                    &[],
                )
                .current_dir(dst)
                .output()
                .unwrap();
            assert!(!missing.status.success());
            assert!(
                repo.git_og(&["-C", dst, "notes", "--ref=ai", "show", "HEAD"])
                    .is_err()
            );
        }
        // A depth-one checkout can have fetched the parents separately.
        let shallow = repo.path().join(".git/shallow");
        let lock = repo.path().join(".git/shallow.lock");
        std::fs::write(&shallow, &tip).unwrap();
        std::fs::write(&lock, "busy").unwrap();
        assert!(
            repo.git_og(&["show", "-s", "--format=%P", "HEAD"])
                .unwrap()
                .trim()
                .is_empty()
        );
        let output = run_ci_local_merge(&repo, tip.trim(), &head, &stale);
        assert_eq!(std::fs::read_to_string(&shallow).unwrap(), tip);
        assert_eq!(std::fs::read_to_string(&lock).unwrap(), "busy");
        if squash {
            assert_ci_rewrite_succeeded(&output);
            assert_eq!(authorship_files(&repo, tip.trim()), ["feature.txt"]);
        } else {
            assert!(output.contains("skipped simple merge"), "{output}");
            assert!(repo.read_authorship_note(tip.trim()).is_none());
        }
    }
}

#[test]
fn test_ci_local_shallow_rebase_with_materialized_parents() {
    check_shallow_rebase(false);
}

#[test]
fn test_ci_local_shallow_rebase_incomplete_history_can_be_retried() {
    check_shallow_rebase(true);
}

fn check_shallow_rebase(incomplete: bool) {
    let repo = TestRepo::new();
    let base = setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    for name in ["first.txt", "second.txt"] {
        let mut file = repo.filename(name);
        file.set_contents(crate::lines!["edit".ai()]);
        repo.stage_all_and_commit(name).unwrap();
        file.assert_committed_lines(crate::lines!["edit".ai()]);
    }
    let head = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["commit", "--allow-empty", "-m", "upstream"])
        .unwrap();
    repo.git_og(&["rebase", "main", "feature"]).unwrap();
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--ff-only", "feature"]).unwrap();
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let first = repo.git_og(&["rev-parse", "HEAD^"]).unwrap();
    let shallow = repo.path().join(".git/shallow");
    let lock = repo.path().join(".git/shallow.lock");
    std::fs::write(&lock, "busy").unwrap();
    let args = merge_args(tip.trim(), head.trim(), &base);
    if incomplete {
        // Cutting either the source range or the landing walk short
        // must not write a squash note that would poison the full retry.
        for boundary in [&first, &head] {
            std::fs::write(&shallow, boundary).unwrap();
            let result = repo
                .git_ai_command_without_pre_sync_for_test(&args, &[])
                .output()
                .unwrap();
            assert!(!result.status.success());
            assert!(String::from_utf8_lossy(&result.stderr).contains("fetch full history"));
            assert!(repo.read_authorship_note(first.trim()).is_none());
            assert!(repo.read_authorship_note(tip.trim()).is_none());
            assert_eq!(std::fs::read_to_string(&shallow).unwrap(), *boundary);
        }
        std::fs::remove_file(&shallow).unwrap();
    } else {
        std::fs::write(&shallow, &tip).unwrap();
        // Do not ask a partial clone to fetch history behind our back.
        repo.git_og(&["config", "remote.offline.promisor", "true"])
            .unwrap();
        let result = repo
            .git_ai_command_without_pre_sync_for_test(&args, &[])
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("fetch full history"));
        assert!(repo.read_authorship_note(tip.trim()).is_none());
        repo.git_og(&["config", "--unset", "remote.offline.promisor"])
            .unwrap();
    }
    let (output, spawns) = merge_with_spawn_log(&repo, &args);
    assert!(!spawns.lines().any(|command| command == "fetch"));
    assert!(output.contains("Detected rebase merge"), "{output}");
    assert_eq!(authorship_files(&repo, first.trim()), ["first.txt"]);
    assert_eq!(authorship_files(&repo, tip.trim()), ["second.txt"]);
    if !incomplete {
        assert_eq!(std::fs::read_to_string(shallow).unwrap(), tip);
    }
    assert_eq!(std::fs::read_to_string(lock).unwrap(), "busy");
}

#[test]
fn test_ci_squash_merge_multiple_files() {
    let repo = TestRepo::new();
    let base_sha = setup_main(&repo);

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    let mut api = repo.filename("api.js");
    let mut view = repo.filename("view.js");
    api.set_contents(crate::lines![
        "export const handler = () => {".ai(),
        "  return 'ok';".ai(),
        "};".ai()
    ]);
    view.set_contents(crate::lines![
        "export function View() {".ai(),
        "  return handler();".ai(),
        "}".ai()
    ]);
    let head_sha = repo
        .stage_all_and_commit("add ai feature files")
        .unwrap()
        .commit_sha;

    let merge_sha = squash_feature_with_raw_git(&repo, "squash feature files");
    let output = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);
    assert_ci_rewrite_succeeded(&output);

    api.assert_lines_and_blame(crate::lines![
        "export const handler = () => {".ai(),
        "  return 'ok';".ai(),
        "};".ai()
    ]);
    view.assert_lines_and_blame(crate::lines![
        "export function View() {".ai(),
        "  return handler();".ai(),
        "}".ai()
    ]);
}

#[test]
fn test_ci_squash_merge_mixed_ai_and_human_content() {
    let repo = TestRepo::new();
    let base_sha = setup_main(&repo);

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    let mut mixed = repo.filename("mixed.js");
    mixed.set_contents(crate::lines![
        "// Human-written setup",
        "const flag = true;",
        "// AI generated helper".ai(),
        "function helper() {".ai(),
        "  return flag;".ai(),
        "}".ai(),
        "// Human-written footer"
    ]);
    let head_sha = repo
        .stage_all_and_commit("add mixed feature")
        .unwrap()
        .commit_sha;

    let merge_sha = squash_feature_with_raw_git(&repo, "squash mixed feature");
    let output = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);
    assert_ci_rewrite_succeeded(&output);

    mixed.assert_lines_and_blame(crate::lines![
        "// Human-written setup".human(),
        "const flag = true;".human(),
        "// AI generated helper".ai(),
        "function helper() {".ai(),
        "  return flag;".ai(),
        "}".ai(),
        "// Human-written footer".human()
    ]);
}

#[test]
fn test_ci_squash_merge_no_notes_no_authorship_created() {
    let repo = TestRepo::new();

    let file_path = repo.path().join("feature.txt");
    std::fs::write(&file_path, "base\n").unwrap();
    repo.git_og(&["add", "feature.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "base"]).unwrap();
    let base_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    repo.git_og(&["branch", "-M", "main"]).unwrap();

    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    std::fs::write(&file_path, "base\nhuman change\n").unwrap();
    repo.git_og(&["commit", "-am", "human feature"]).unwrap();
    let head_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    let merge_sha = squash_feature_with_raw_git(&repo, "squash human feature");
    let output = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);

    assert!(
        output.contains("no AI authorship to track"),
        "expected ci local merge to report no authorship, got: {output}"
    );
    assert!(
        repo.read_authorship_note(&merge_sha).is_none(),
        "expected no authorship note when source commits have no notes"
    );
}

#[test]
fn test_ci_squash_after_independent_identical_edit() {
    check_ci_squash_after_identical_edit(false);
}

#[test]
fn test_ci_squash_after_identical_edit_with_upstream_rename() {
    check_ci_squash_after_identical_edit(true);
}

fn check_ci_squash_after_identical_edit(rename: bool) {
    let repo = TestRepo::new();
    setup_main(&repo);
    let mut settings = repo.filename("base.txt");
    settings.set_contents(crate::lines!["unchanged settings", "original"]);
    let base = repo.stage_all_and_commit("settings").unwrap().commit_sha;
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    settings.set_contents(crate::lines!["unchanged settings", "edited"]);
    let mut first = repo.filename("first.txt");
    first.set_contents(crate::lines!["first".ai()]);
    let a = repo.stage_all_and_commit("first").unwrap().commit_sha;
    first.assert_lines_and_blame(crate::lines!["first".ai()]);
    let mut second = repo.filename("second.txt");
    second.set_contents(crate::lines!["second".ai()]);
    let b = repo.stage_all_and_commit("second").unwrap().commit_sha;
    second.assert_lines_and_blame(crate::lines!["second".ai()]);

    repo.git_og(&["checkout", "main"]).unwrap();
    if rename {
        repo.git_og(&["mv", "base.txt", "config.txt"]).unwrap();
        repo.git_og(&["commit", "-m", "rename"]).unwrap();
        // Even a clean replay with identical metadata isn't evidence that the
        // independently landed cherry-pick belongs to this squash.
        repo.git_og(&["cherry-pick", &a]).unwrap();
    } else {
        // Same patch, message and date, different author.
        repo.git_og(&["checkout", &a, "--", "base.txt", "first.txt"])
            .unwrap();
        repo.git_og(&["commit", "-C", &a, "--author=Teammate <other@example.com>"])
            .unwrap();
    }
    let independent = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    repo.git_og(&["commit", "-C", &b]).unwrap();
    let squash = repo.git_og(&["rev-parse", "HEAD"]).unwrap();

    let output = run_ci_local_merge(&repo, squash.trim(), &b, &base);
    assert!(output.contains("Detected squash merge"), "{output}");
    assert!(repo.read_authorship_note(independent.trim()).is_none());
    first.assert_lines_and_blame(crate::lines!["first".unattributed_human()]);
    second.assert_lines_and_blame(crate::lines!["second".ai()]);
}

#[test]
fn test_ci_rebase_merge_with_repeated_patch() {
    for boundary in ["HEAD~4", "HEAD~2"] {
        let repo = TestRepo::new();
        let base = setup_main(&repo);
        repo.git(&["checkout", "-b", "feature"]).unwrap();
        let mut flag = repo.filename("base.txt");
        flag.set_contents(crate::lines!["enabled".human()]);
        let first = repo.stage_all_and_commit("enable").unwrap().commit_sha;
        flag.assert_lines_and_blame(crate::lines!["enabled".human()]);
        let first_note = repo.read_authorship_note(&first);
        flag.set_contents(crate::lines!["base".human()]);
        repo.stage_all_and_commit("disable").unwrap();
        flag.assert_lines_and_blame(crate::lines!["base".human()]);

        // Same edit, author and message, but only the second edit was AI.
        flag.set_contents(crate::lines!["enabled".ai()]);
        repo.stage_all_and_commit("enable").unwrap();
        flag.assert_lines_and_blame(crate::lines!["enabled".ai()]);
        let mut last = repo.filename("last.txt");
        last.set_contents(crate::lines!["last".ai()]);
        let head = repo.stage_all_and_commit("last").unwrap().commit_sha;
        last.assert_lines_and_blame(crate::lines!["last".ai()]);

        repo.git_og(&["rebase", "--force-rebase", "--signoff", boundary])
            .unwrap();
        let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
        let output = run_ci_local_merge(&repo, tip.trim(), &head, &base);
        assert!(output.contains("Detected rebase merge"), "{output}");
        assert_eq!(repo.read_authorship_note(&first), first_note);
        flag.assert_lines_and_blame(crate::lines!["enabled".ai()]);
        last.assert_lines_and_blame(crate::lines!["last".ai()]);
    }
}

#[test]
fn test_ci_rebase_merge_with_unchanged_prefix() {
    let repo = TestRepo::new();
    let base = setup_main(&repo);
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    let files = ["prefix.txt", "middle.txt", "last.txt"];
    for name in files {
        let mut file = repo.filename(name);
        file.set_contents(crate::lines![name.ai()]);
        repo.stage_all_and_commit(name).unwrap();
        file.assert_lines_and_blame(crate::lines![name.ai()]);
    }
    let head = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    // Leave the first commit unchanged and replay the remaining two.
    repo.git_og(&[
        "-c",
        "user.name=Rebaser",
        "rebase",
        "--force-rebase",
        "HEAD~2",
    ])
    .unwrap();
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    assert_ne!(tip, head);
    let output = run_ci_local_merge(&repo, tip.trim(), head.trim(), &base);
    assert!(output.contains("Detected rebase merge"), "{output}");
    for name in files {
        repo.filename(name)
            .assert_lines_and_blame(crate::lines![name.ai()]);
    }
}

#[test]
fn test_ci_squash_after_matching_empty_commit() {
    let repo = TestRepo::new();
    let base = setup_main(&repo);
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    repo.git_og(&["commit", "--allow-empty", "-m", "rerun CI"])
        .unwrap();
    let mut file = repo.filename("feature.txt");
    file.set_contents(crate::lines!["feature".ai()]);
    let head = repo.stage_all_and_commit("feature").unwrap().commit_sha;
    file.assert_lines_and_blame(crate::lines!["feature".ai()]);

    repo.git_og(&["checkout", "main"]).unwrap();
    // Identical author, date and message, different commit.
    repo.git_og(&[
        "-c",
        "user.name=Other",
        "commit",
        "--allow-empty",
        "-C",
        "feature^",
    ])
    .unwrap();
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    repo.git_og(&["commit", "-C", "feature"]).unwrap();
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();

    let output = run_ci_local_merge(&repo, tip.trim(), &head, &base);
    assert!(output.contains("Detected squash merge"), "{output}");
    file.assert_lines_and_blame(crate::lines!["feature".ai()]);
}

#[test]
fn test_ci_rebase_merge_with_empty_middle_and_tip() {
    check_empty_rebase(false, false);
    check_empty_rebase(false, true);
}

#[test]
fn test_ci_rebase_merge_dropping_empty_commits() {
    check_empty_rebase(true, true);
    check_empty_rebase(true, false);
}

fn check_empty_rebase(drop_empty: bool, stale: bool) {
    let repo = TestRepo::new();
    let original_base = setup_main(&repo);
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    if drop_empty {
        repo.git_og(&["commit", "--allow-empty", "-m", "start CI"])
            .unwrap();
    }
    // The raw-diff fast path must work even when user config leaves
    // non-UTF-8 bytes unquoted (filesystems permitting).
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        repo.git_og(&["config", "core.quotePath", "false"]).unwrap();
        let path = std::ffi::OsStr::from_bytes(b"odd\xff\nname");
        std::fs::write(repo.path().join(path), b"data").unwrap();
    }
    let files = ["first.txt", "second.txt"];
    for name in files {
        let mut file = repo.filename(name);
        file.set_contents(crate::lines![name.ai()]);
        repo.stage_all_and_commit(name).unwrap();
        file.assert_lines_and_blame(crate::lines![name.ai()]);
        repo.git_og(&["commit", "--allow-empty", "-m", "rerun CI"])
            .unwrap();
    }
    let head = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "main"]).unwrap();
    for _ in 0..3 {
        repo.git_og(&["commit", "--allow-empty", "-m", "advance main"])
            .unwrap();
    }
    let upstream = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["notes", "--ref=ai", "add", "-m", "existing note"])
        .unwrap();
    let base = if stale { &original_base } else { &upstream };
    let mode = if drop_empty {
        "--no-keep-empty"
    } else {
        "--keep-empty"
    };
    repo.git_og(&["rebase", mode, "main", "feature"]).unwrap();
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();

    let origin = tempfile::tempdir().unwrap();
    let path = origin.path().to_str().unwrap();
    repo.git_og(&["init", "--bare", path]).unwrap();
    repo.git_og(&["remote", "add", "origin", path]).unwrap();
    let args = merge_args(tip.trim(), head.trim(), base.trim());
    let (skip_push, args) = args.split_last().unwrap();
    assert_eq!(*skip_push, "--skip-push");
    let (output, spawns) = merge_with_spawn_log(&repo, args);
    // Identical blob transitions should not open and diff the blobs.
    assert!(!spawns.lines().any(|cmd| cmd == "patch-id"));
    assert!(output.contains("Detected rebase merge"), "{output}");
    assert_eq!(
        repo.git_og(&["notes", "--ref=ai", "show", upstream.trim()])
            .unwrap(),
        "existing note\n"
    );
    let revisions = if drop_empty {
        ["HEAD", "HEAD~1"]
    } else {
        ["HEAD~1", "HEAD~3"]
    };
    for rev in revisions {
        let sha = repo.git_og(&["rev-parse", rev]).unwrap();
        let remote = repo
            .git_og(&["--git-dir", path, "notes", "--ref=ai", "show", sha.trim()])
            .unwrap();
        assert_eq!(
            remote.trim(),
            repo.read_authorship_note(sha.trim()).unwrap().trim()
        );
    }
    for name in files {
        repo.filename(name)
            .assert_lines_and_blame(crate::lines![name.ai()]);
    }
}

#[test]
fn test_ci_rebase_merge_after_upstream_rename() {
    check_rename_rebase(false, &["rebase", "main", "feature"]);
}

#[test]
fn test_ci_rebase_merge_after_rename_with_short_base() {
    check_rename_rebase(true, &["rebase", "main", "feature"]);
}

#[test]
fn test_ci_rebase_merge_with_signoff() {
    check_rename_rebase(false, &["rebase", "--signoff", "main", "feature"]);
}

fn check_rename_rebase(short_base: bool, rebase: &[&str]) {
    let repo = TestRepo::new();
    setup_main(&repo);
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    repo.filename("base.txt")
        .set_contents(crate::lines!["edited"]);
    let mut feature = repo.filename("feature.txt");
    feature.set_contents(crate::lines!["feature".ai()]);
    repo.stage_all_and_commit("edit settings and add feature")
        .unwrap();
    feature.assert_lines_and_blame(crate::lines!["feature".ai()]);
    let mut other = repo.filename("other.txt");
    other.set_contents(crate::lines!["other".ai()]);
    let head = repo.stage_all_and_commit("add other").unwrap().commit_sha;
    other.assert_lines_and_blame(crate::lines!["other".ai()]);

    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["mv", "base.txt", "config.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "rename settings"]).unwrap();
    let base = repo
        .git_og(&[
            "rev-parse",
            if short_base { "--short" } else { "--verify" },
            "HEAD",
        ])
        .unwrap();
    repo.git_og(rebase).unwrap();
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();

    let (output, spawns) = merge_with_spawn_log(&repo, &merge_args(tip.trim(), &head, base.trim()));
    // One PR enumeration and one bounded walk, not a second full base range.
    let walks = spawns
        .lines()
        .take_while(|cmd| *cmd != "log")
        .filter(|cmd| *cmd == "rev-list")
        .count();
    assert!(walks <= 2, "{walks} history walks before provenance check");
    // One exact replay proves the rename without also diffing both versions.
    assert!(!spawns.lines().any(|cmd| cmd == "patch-id"));
    assert!(output.contains("Detected rebase merge"), "{output}");
    feature.assert_lines_and_blame(crate::lines!["feature".ai()]);
    other.assert_lines_and_blame(crate::lines!["other".ai()]);
}

#[test]
fn test_ci_rebase_merge_commit_order_pairing() {
    check_overlapping_rebase(None);
}

#[test]
fn test_ci_rebase_proof_does_not_run_external_merge_driver() {
    check_overlapping_rebase(Some(MergeProbe::Driver));
}

#[test]
fn test_ci_rebase_proof_does_not_run_external_filters() {
    check_overlapping_rebase(Some(MergeProbe::Filters));
}

#[test]
fn test_ci_rebase_apply_with_binary_merge_attribute() {
    let repo = TestRepo::new();
    setup_main(&repo);
    std::fs::write(repo.path().join(".gitattributes"), "*.txt -merge\n").unwrap();
    let mut files = [repo.filename("a.txt"), repo.filename("b.txt")];
    for file in &mut files {
        file.set_contents(crate::lines!["base", "a", "b", "c", "d", "old"]);
    }
    repo.stage_all_and_commit("settings").unwrap();
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    for file in &mut files {
        file.set_contents(crate::lines!["base", "a", "b", "c", "d", "new".ai()]);
        repo.stage_all_and_commit("change last line").unwrap();
    }
    let head = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "main"]).unwrap();
    for file in &mut files {
        file.set_contents(crate::lines!["upstream", "a", "b", "c", "d", "old"]);
    }
    let base = repo.stage_all_and_commit("advance").unwrap().commit_sha;
    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["rebase", "--apply", "main"]).unwrap();
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();

    let (output, spawns) = merge_with_spawn_log(&repo, &merge_args(tip.trim(), head.trim(), &base));
    assert!(output.contains("Detected rebase merge"), "{output}");
    assert!(spawns.lines().filter(|cmd| *cmd == "merge-tree").count() <= 2);
    for file in &mut files {
        file.assert_lines_and_blame(crate::lines!["upstream", "a", "b", "c", "d", "new".ai()]);
    }
}

enum MergeProbe {
    Driver,
    Filters,
}

fn check_overlapping_rebase(probe: Option<MergeProbe>) {
    let repo = TestRepo::new();
    setup_main(&repo);
    let mut file_a = repo.filename("file_a.txt");
    file_a.set_contents(crate::lines!["original", "unchanged", "old"]);
    let base_sha = repo.stage_all_and_commit("add file_a").unwrap().commit_sha;

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file_a.set_contents(crate::lines!["original", "unchanged", "ai content".ai()]);
    let feature_sha1 = repo.stage_all_and_commit("edit file_a").unwrap().commit_sha;

    let mut file_b = repo.filename("file_b.txt");
    file_b.set_contents(crate::lines!["ai content in file_b".ai()]);
    let feature_sha2 = repo.stage_all_and_commit("add file_b").unwrap().commit_sha;

    repo.git_og(&["checkout", "main"]).unwrap();
    // The rebase is clean, but the surrounding context of the first patch changes.
    std::fs::write(repo.path().join("file_a.txt"), "main-only\nunchanged\nold").unwrap();
    repo.git_og(&["add", "file_a.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "advance main"]).unwrap();

    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["rebase", "main"]).unwrap();
    let new_sha2 = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let new_sha1 = repo
        .git_og(&["rev-parse", "HEAD~1"])
        .unwrap()
        .trim()
        .to_string();

    assert_ne!(new_sha1, feature_sha1);
    assert_ne!(new_sha2, feature_sha2);

    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--ff-only", "feature"]).unwrap();

    repo.git_og(&["config", "log.abbrevCommit", "true"])
        .unwrap();
    let driver = matches!(probe, Some(MergeProbe::Driver));
    let base_sha = if let Some(probe) = probe {
        let attribute = match probe {
            MergeProbe::Driver => {
                repo.git_og(&[
                    "config",
                    "merge.probe.driver",
                    "echo ran > driver-ran && git merge-file %A %O %B",
                ])
                .unwrap();
                "merge"
            }
            MergeProbe::Filters => {
                repo.git_og(&["config", "merge.renormalize", "true"])
                    .unwrap();
                for key in ["filter.probe.clean", "filter.probe.smudge"] {
                    repo.git_og(&["config", key, "echo ran > driver-ran && cat"])
                        .unwrap();
                }
                "filter"
            }
        };
        std::fs::write(
            repo.path().join(".gitattributes"),
            format!("file_a.txt {attribute}=probe\n"),
        )
        .unwrap();
        repo.git_og(&["rev-parse", "HEAD~2"])
            .unwrap()
            .trim()
            .to_owned()
    } else {
        base_sha
    };
    if driver {
        // A patch ID alone cannot prove a replay. Never run a configured
        // driver or claim an earlier commit without proof, even here.
        let notes = repo.git_og(&["rev-parse", "refs/notes/ai"]).unwrap();
        let output = run_ci_local_merge(&repo, &new_sha2, &feature_sha2, &base_sha);
        assert!(!repo.path().join("driver-ran").exists());
        assert!(output.contains("cannot safely replay"), "{output}");
        assert!(repo.read_authorship_note(&new_sha1).is_none());
        // Squash reconstruction can carry entries for both paths, but
        // must not relabel the earlier commit in blame.
        file_a.assert_lines_and_blame(crate::lines![
            "main-only",
            "unchanged",
            "ai content".unattributed_human()
        ]);
        file_b.assert_lines_and_blame(crate::lines!["ai content in file_b".ai()]);
        repo.git_og(&["update-ref", "refs/notes/ai", notes.trim()])
            .unwrap();
        repo.git_og(&["config", "--unset", "merge.probe.driver"])
            .unwrap();
    }
    let output = run_ci_local_merge(&repo, &new_sha2, &feature_sha2, &base_sha);
    assert!(!repo.path().join("driver-ran").exists());
    assert!(output.contains("Detected rebase merge"), "{output}");
    assert_ci_rewrite_succeeded(&output);

    let files1 = authorship_files(&repo, &new_sha1);
    let files2 = authorship_files(&repo, &new_sha2);

    assert!(
        files1.iter().any(|file| file.contains("file_a")),
        "rebased commit 1 should reference file_a.txt, got: {files1:?}"
    );
    assert!(
        !files1.iter().any(|file| file.contains("file_b")),
        "rebased commit 1 should not reference file_b.txt, got: {files1:?}"
    );
    assert!(
        files2.iter().any(|file| file.contains("file_b")),
        "rebased commit 2 should reference file_b.txt, got: {files2:?}"
    );
    assert!(
        !files2.iter().any(|file| file.contains("file_a")),
        "rebased commit 2 should not reference file_a.txt, got: {files2:?}"
    );
}

#[test]
fn test_ci_local_sync_skips_when_current_rebased_commit_already_has_note() {
    let repo = direct_test_repo();

    let mut base_file = repo.filename("base.txt");
    base_file.set_contents(crate::lines!["base content"]);
    repo.stage_all_and_commit("Initial commit").unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();

    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut feature_file = repo.filename("feature.txt");
    feature_file.set_contents(crate::lines!["ai content".ai()]);
    let previous_head_sha = repo.stage_all_and_commit("Add feature").unwrap().commit_sha;

    repo.git_og(&["checkout", "main"]).unwrap();
    let mut main_file = repo.filename("main_only.txt");
    main_file.set_contents(crate::lines!["main-only content"]);
    repo.git_og(&["add", "main_only.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "Advance main"]).unwrap();
    let base_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["rebase", "main"]).unwrap();
    let current_head_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    let gitai_repo =
        GitAiRepository::find_repository_in_path(repo.path().to_str().expect("repo path"))
            .expect("git-ai repo");
    let existing_note = "client-side-note-that-ci-must-not-overwrite";
    write_note(&gitai_repo, &current_head_sha, existing_note).expect("add existing current note");

    let output = repo
        .git_ai(&[
            "ci",
            "local",
            "sync",
            "--previous-head-sha",
            previous_head_sha.as_str(),
            "--base-ref",
            "main",
            "--base-sha",
            base_sha.as_str(),
            "--head-sha",
            current_head_sha.as_str(),
            "--skip-fetch-notes",
            "--skip-push",
        ])
        .expect("ci local sync should succeed");

    assert!(
        output.contains("Local CI (sync): skipped PR sync with existing authorship"),
        "Expected existing-note skip, got: {}",
        output
    );
    let current_note = repo
        .read_authorship_note(&current_head_sha)
        .map(|note| note.trim().to_string());
    assert_eq!(
        current_note.as_deref(),
        Some(existing_note),
        "CI sync must not overwrite a current commit note that already exists"
    );
}

fn github_sync(repo: &TestRepo, base: &str, before: &str, after: &str) -> (String, String) {
    github_event(repo, base, after, Some(before), None)
}

fn github_event(
    repo: &TestRepo,
    base: &str,
    after: &str,
    before: Option<&str>,
    merged: Option<&str>,
) -> (String, String) {
    github_event_at(repo, base, after, before, merged, None)
}

fn github_event_at(
    repo: &TestRepo,
    base: &str,
    after: &str,
    before: Option<&str>,
    merged: Option<&str>,
    merged_at: Option<&str>,
) -> (String, String) {
    github_event_from(repo, base, after, before, merged, merged_at, repo.path())
}

fn github_event_from(
    repo: &TestRepo,
    base: &str,
    after: &str,
    before: Option<&str>,
    merged: Option<&str>,
    merged_at: Option<&str>,
    source: &std::path::Path,
) -> (String, String) {
    // Use only this test repository for the Actions clone, PR fetch and notes push.
    repo.git_og(&["update-ref", "refs/pull/42/head", after])
        .unwrap();
    if let Some(before) = before {
        repo.git_og(&["update-ref", "refs/pull/42/before", before])
            .unwrap();
    }
    let url = url::Url::from_directory_path(repo.path()).unwrap();
    let remote = serde_json::json!({ "clone_url": url.as_str() });
    let source_url = url::Url::from_directory_path(source).unwrap();
    let event = serde_json::json!({
        "action": if merged.is_some() { "closed" } else { "synchronize" },
        "before": before, "after": after,
        "pull_request": {
            "number": 42, "merged": merged.is_some(), "merge_commit_sha": merged,
            "merged_at": merged_at,
            "base": { "ref": "main", "sha": base, "repo": remote },
            "head": { "ref": "feature", "sha": after, "repo": {"clone_url": source_url.as_str()} }
        }
    });
    let mut file = tempfile::NamedTempFile::new().unwrap();
    serde_json::to_writer(&mut file, &event).unwrap();
    let log = tempfile::NamedTempFile::new().unwrap();
    let output = repo
        .git_ai_command_without_pre_sync_for_test(
            &["ci", "github", "run"],
            &[
                ("GITHUB_EVENT_NAME", "pull_request"),
                ("GITHUB_EVENT_PATH", file.path().to_str().unwrap()),
                ("GIT_AI_SPAWN_LOG", log.path().to_str().unwrap()),
                ("GIT_AUTHOR_NAME", "Test"),
                ("GIT_AUTHOR_EMAIL", "test@example.com"),
                ("GIT_COMMITTER_NAME", "Test"),
                ("GIT_COMMITTER_EMAIL", "test@example.com"),
            ],
        )
        .env_remove("GITHUB_TOKEN")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    (
        String::from_utf8(output.stdout).unwrap(),
        std::fs::read_to_string(log.path()).unwrap(),
    )
}

#[test]
fn test_ci_github_sync_preserves_order_when_repeated_edits_are_reworded() {
    let repo = TestRepo::new();
    setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut flag = repo.filename("base.txt");
    flag.set_contents(crate::lines!["enabled".human()]);
    repo.stage_all_and_commit("enable").unwrap();
    flag.assert_committed_lines(crate::lines!["enabled".human()]);
    flag.set_contents(crate::lines!["base".human()]);
    repo.stage_all_and_commit("disable").unwrap();
    flag.assert_committed_lines(crate::lines!["base".human()]);
    flag.set_contents(crate::lines!["enabled".ai()]);
    let before = repo.stage_all_and_commit("enable").unwrap().commit_sha;
    flag.assert_committed_lines(crate::lines!["enabled".ai()]);

    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["commit", "--allow-empty", "-m", "advance"])
        .unwrap();
    let base = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["rebase", "main"]).unwrap();
    // Explicit before/after ranges on synchronize aren't subject to
    // merge-time heuristics, even when the last edit happened much later.
    repo.git_og_with_env(
        &["commit", "--amend", "-m", "reworded"],
        &[("GIT_COMMITTER_DATE", "2030-01-02T00:00:00Z")],
    )
    .unwrap();
    let after = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    // Same edits but a different author might be a replacement, not a rebase.
    repo.git_og(&[
        "commit",
        "--amend",
        "-m",
        "reworded",
        "--author=Editor <editor@example.com>",
        "--date=2024-01-01T00:00:00Z",
    ])
    .unwrap();
    let replacement = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let (output, _) = github_sync(&repo, base.trim(), &before, replacement.trim());
    assert!(
        repo.read_authorship_note(replacement.trim()).is_none(),
        "{output}"
    );
    repo.git_og(&["reset", "--hard", after.trim()]).unwrap();
    let (output, spawns) = github_sync(&repo, base.trim(), &before, after.trim());
    assert!(
        output.contains("GitHub CI: authorship rewritten successfully"),
        "{output}"
    );
    flag.assert_lines_and_blame(crate::lines!["enabled".ai()]);
    repo.git_og(&["checkout", "--detach", "HEAD~2"]).unwrap();
    flag.assert_lines_and_blame(crate::lines!["enabled".human()]);
    assert!(
        !spawns
            .lines()
            .any(|cmd| matches!(cmd, "range-diff" | "merge-tree" | "diff-tree"))
    );
}

#[test]
fn test_ci_github_sync_with_stale_base_never_credits_main() {
    let repo = TestRepo::new();
    setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut first = repo.filename("first.txt");
    first.set_contents(crate::lines!["first".ai()]);
    let a = repo.stage_all_and_commit("first").unwrap().commit_sha;
    first.assert_committed_lines(crate::lines!["first".ai()]);
    let mut last = repo.filename("last.txt");
    last.set_contents(crate::lines!["last".ai()]);
    let before = repo.stage_all_and_commit("last").unwrap().commit_sha;
    last.assert_committed_lines(crate::lines!["last".ai()]);

    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["commit", "--allow-empty", "-m", "advance"])
        .unwrap();
    let stale = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", &a, "--", "first.txt"]).unwrap();
    repo.git_og(&["commit", "-C", &a]).unwrap();
    let teammate = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["rebase", "main"]).unwrap(); // drops the duplicate edit
    let after = repo.git_og(&["rev-parse", "HEAD"]).unwrap();

    repo.git_og(&["tag", "main", stale.trim()]).unwrap(); // not the base branch
    let (output, _) = github_sync(&repo, stale.trim(), &before, after.trim());
    assert!(
        repo.read_authorship_note(teammate.trim()).is_none(),
        "{output}"
    );
    first.assert_lines_and_blame(crate::lines!["first".unattributed_human()]);
    // Local CI may have only a remote-tracking branch and a shadowing
    // tag. Neither the tag nor the supplied stale SHA is today's base.
    repo.git_og(&["update-ref", "refs/remotes/origin/main", teammate.trim()])
        .unwrap();
    repo.git_og(&["branch", "-D", "main"]).unwrap();
    let args = [
        "ci",
        "local",
        "sync",
        "--base-ref",
        "main",
        "--base-sha",
        stale.trim(),
        "--previous-head-sha",
        &before,
        "--head-sha",
        after.trim(),
        "--skip-fetch",
        "--skip-push",
    ];
    let output = repo.git_ai(&args).unwrap();
    assert!(
        repo.read_authorship_note(teammate.trim()).is_none(),
        "{output}"
    );
    first.assert_lines_and_blame(crate::lines!["first".unattributed_human()]);

    // A shallow main tip hides the teammate from ^origin/main. Both
    // edits still match exactly, but that must not credit main.
    let newer = repo
        .git_og(&[
            "commit-tree",
            "origin/main^{tree}",
            "-p",
            teammate.trim(),
            "-m",
            "advance",
        ])
        .unwrap();
    repo.git_og(&["update-ref", "refs/remotes/origin/main", newer.trim()])
        .unwrap();
    // An outdated local branch must not silently mask upstream history.
    repo.git_og(&["branch", "main", stale.trim()]).unwrap();
    let ambiguous = repo
        .git_ai_command_without_pre_sync_for_test(&args, &[])
        .output()
        .unwrap();
    assert!(repo.read_authorship_note(teammate.trim()).is_none());
    assert!(!ambiguous.status.success());
    assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("refs/remotes/origin/main"));
    let mut qualified = args;
    qualified[4] = "origin/main";
    repo.git_ai(&qualified).unwrap();
    assert!(repo.read_authorship_note(teammate.trim()).is_none());
    repo.git_og(&["branch", "-D", "main"]).unwrap();

    std::fs::write(repo.path().join(".git/shallow"), newer).unwrap();
    let result = repo
        .git_ai_command_without_pre_sync_for_test(&args, &[])
        .output()
        .unwrap();
    assert!(repo.read_authorship_note(teammate.trim()).is_none());
    assert!(repo.read_authorship_note(after.trim()).is_none());
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("fetch full history"));
}

#[test]
fn test_ci_github_sync_keeps_only_exact_edits_across_a_conflict() {
    let repo = TestRepo::new();
    setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut first = repo.filename("first.txt");
    first.set_contents(crate::lines!["first".ai()]);
    let original_first = repo.stage_all_and_commit("first").unwrap().commit_sha;
    first.assert_committed_lines(crate::lines!["first".ai()]);
    let mut conflict = repo.filename("base.txt");
    conflict.set_contents(crate::lines!["proposed".ai()]);
    let before = repo.stage_all_and_commit("second").unwrap().commit_sha;
    conflict.assert_committed_lines(crate::lines!["proposed".ai()]);

    repo.git_og(&["checkout", "main"]).unwrap();
    std::fs::write(repo.path().join("base.txt"), "upstream\n").unwrap();
    repo.git_og(&["commit", "-am", "advance"]).unwrap();
    let base = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "feature"]).unwrap();
    assert!(repo.git_og(&["rebase", "main"]).is_err());
    std::fs::write(repo.path().join("base.txt"), "resolved\n").unwrap();
    repo.git_og(&["add", "base.txt"]).unwrap();
    repo.git_og_with_env(&["rebase", "--continue"], &[("GIT_EDITOR", "true")])
        .unwrap();
    let after = repo.git_og(&["rev-parse", "HEAD"]).unwrap();

    // A note from an earlier rewrite can also mention a path its commit
    // didn't touch. It must not carry this unrelated path onto the new base.
    let raw = repo.read_authorship_note(&original_first).unwrap();
    let mut log = AuthorshipLog::deserialize_from_string(&raw).unwrap();
    let mut extra = log.attestations[0].clone();
    extra.file_path = "base.txt".into();
    let stale_id = "s_abcdef0123456789";
    let record = log.metadata.sessions.values().next().unwrap().clone();
    log.metadata.sessions.insert(stale_id.into(), record);
    extra.entries[0].hash = stale_id.into();
    log.attestations.push(extra);
    let gitai = GitAiRepository::find_repository_in_path(repo.path().to_str().unwrap()).unwrap();
    write_note(&gitai, &original_first, &log.serialize_to_string().unwrap()).unwrap();

    // A replacement with a shared edit but different provenance is ambiguous.
    repo.git_og(&["commit", "--amend", "-m", "replacement"])
        .unwrap();
    let replacement = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let (output, _) = github_sync(&repo, base.trim(), &before, replacement.trim());
    assert!(
        output.contains("GitHub CI: skipped non-rebase PR sync"),
        "{output}"
    );
    first.assert_lines_and_blame(crate::lines!["first".unattributed_human()]);

    repo.git_og(&["reset", "--hard", after.trim()]).unwrap();
    let (output, spawns) = github_sync(&repo, base.trim(), &before, after.trim());
    assert!(
        output.contains("GitHub CI: authorship rewritten successfully"),
        "{output}"
    );
    first.assert_lines_and_blame(crate::lines!["first".ai()]);
    let new_first = repo.git_og(&["rev-parse", "HEAD^"]).unwrap();
    assert_eq!(authorship_files(&repo, new_first.trim()), ["first.txt"]);
    assert!(
        !repo
            .read_authorship_note(new_first.trim())
            .unwrap()
            .contains(stale_id)
    );
    assert!(repo.read_authorship_note(after.trim()).is_none());
    conflict.assert_lines_and_blame(crate::lines!["resolved".unattributed_human()]);
    assert!(
        !spawns
            .lines()
            .any(|cmd| matches!(cmd, "range-diff" | "merge-tree" | "diff-tree"))
    );

    // A later rebase merge sees the adjusted PR as its input. Its unnoted
    // tip must not hide the earlier AI credit recovered on synchronize.
    repo.git_og_with_env(
        &["rebase", "--force-rebase", "main"],
        &[("GIT_COMMITTER_NAME", "Integrator")],
    )
    .unwrap();
    let merged = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    assert_ne!(merged, after);
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--ff-only", "feature"]).unwrap();
    repo.git_og(&["branch", "-d", "feature"]).unwrap();
    repo.git_og(&["commit", "--allow-empty", "-m", "next PR"])
        .unwrap();
    // A closed event may already name the merged tip as its base.
    let (output, _) = github_event(
        &repo,
        merged.trim(),
        after.trim(),
        None,
        Some(merged.trim()),
    );
    assert_ci_rewrite_succeeded(&output);
    assert!(repo.read_authorship_note("HEAD").is_none());
    first.assert_lines_and_blame(crate::lines!["first".ai()]);
    conflict.assert_lines_and_blame(crate::lines!["resolved".unattributed_human()]);
}

#[test]
fn test_ci_local_fork_fast_forward_never_imports_unproven_main_notes() {
    let repo = TestRepo::new();
    let stale = setup_main(&repo);
    let mut file = repo.filename("upstream.txt");
    file.set_contents(crate::lines!["upstream".ai()]);
    let upstream = repo.stage_all_and_commit("upstream").unwrap().commit_sha;
    file.assert_committed_lines(crate::lines!["upstream".ai()]);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut file = repo.filename("feature.txt");
    file.set_contents(crate::lines!["feature".ai()]);
    let tip = repo.stage_all_and_commit("feature").unwrap().commit_sha;
    file.assert_committed_lines(crate::lines!["feature".ai()]);
    // Both notes exist on the fork, neither on the base repository.
    repo.git_og(&["update-ref", "refs/notes/ai-remote/fork", "refs/notes/ai"])
        .unwrap();
    repo.git_og(&["notes", "--ref=ai", "remove", &upstream, &tip])
        .unwrap();
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--ff-only", "feature"]).unwrap();
    let mut args = merge_args(&tip, &tip, &stale).to_vec();
    args.extend(["--fork-clone-url", repo.path().to_str().unwrap()]);
    let output = repo.git_ai(&args).unwrap();
    assert!(output.contains("fork notes preserved"), "{output}");
    assert!(repo.read_authorship_note(&upstream).is_none());
    assert_eq!(authorship_files(&repo, &tip), ["feature.txt"]);
}

#[test]
fn test_ci_github_closed_stale_fork_cannot_claim_shared_main_history() {
    let repo = TestRepo::new();
    let stale = setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut feature = repo.filename("feature.txt");
    feature.set_contents(crate::lines!["from fork".ai()]);
    let first = repo.stage_all_and_commit("feature").unwrap().commit_sha;
    feature.assert_committed_lines(crate::lines!["from fork".ai()]);
    let note = repo.read_authorship_note(&first).unwrap();
    repo.git_og(&["notes", "--ref=ai", "remove", &first])
        .unwrap();

    repo.git_og(&["checkout", "main"]).unwrap();
    std::fs::write(repo.path().join("upstream.txt"), "upstream\n").unwrap();
    repo.git_og(&["add", "upstream.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "upstream"]).unwrap();
    let upstream = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["merge", "--no-edit", "main"]).unwrap();
    let before = repo.git_og(&["rev-parse", "HEAD"]).unwrap();

    // Both notes exist only in the fork. Only the first belongs to the PR.
    let fork = tempfile::tempdir().unwrap();
    let path = fork.path().to_str().unwrap();
    repo.git_og(&["clone", ".", path]).unwrap();
    let fork_repo = GitAiRepository::find_repository_in_path(path).unwrap();
    write_note(&fork_repo, &first, &note).unwrap();
    let mut unrelated = AuthorshipLog::deserialize_from_string(&note).unwrap();
    unrelated.metadata.base_commit_sha = upstream.trim().to_owned();
    unrelated.attestations[0].file_path = "upstream.txt".into();
    write_note(
        &fork_repo,
        upstream.trim(),
        &unrelated.serialize_to_string().unwrap(),
    )
    .unwrap();

    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["commit", "--allow-empty", "-m", "advance"])
        .unwrap();
    let parent = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let merged = squash_feature_with_raw_git(&repo, "squash fork");
    repo.git_og(&["branch", "-D", "feature"]).unwrap();
    // A shallow boundary at the parent hides its shared ancestor from
    // parent..head, which would make the unrelated fork note look eligible.
    repo.git_og(&["fetch", path, "refs/notes/ai:refs/notes/ai-remote/fork"])
        .unwrap();
    let shallow = repo.path().join(".git/shallow");
    std::fs::write(&shallow, &parent).unwrap();
    let mut args = merge_args(&merged, before.trim(), &stale).to_vec();
    args.extend(["--fork-clone-url", path]);
    let result = repo
        .git_ai_command_without_pre_sync_for_test(&args, &[])
        .output()
        .unwrap();
    assert!(repo.read_authorship_note(upstream.trim()).is_none());
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("fork ancestry"));

    // With only the landing marked shallow the parent..head allowlist
    // is complete. Check local CI, then reset for the GitHub event.
    let saved = repo.git_og(&["rev-parse", "refs/notes/ai"]).unwrap();
    std::fs::write(&shallow, format!("{merged}\n")).unwrap();
    assert_ci_rewrite_succeeded(&repo.git_ai(&args).unwrap());
    assert!(repo.read_authorship_note(upstream.trim()).is_none());
    assert_eq!(authorship_files(&repo, &merged), ["feature.txt"]);
    repo.git_og(&["update-ref", "refs/notes/ai", saved.trim()])
        .unwrap();
    std::fs::remove_file(shallow).unwrap();

    let (output, _) = github_event_from(
        &repo,
        &stale,
        before.trim(),
        None,
        Some(&merged),
        None,
        fork.path(),
    );
    assert_ci_rewrite_succeeded(&output);
    assert!(
        repo.read_authorship_note(upstream.trim()).is_none(),
        "{output}"
    );
    assert_eq!(authorship_files(&repo, &merged), ["feature.txt"]);
    feature.assert_lines_and_blame(crate::lines!["from fork".ai()]);
    repo.filename("upstream.txt")
        .assert_lines_and_blame(crate::lines!["upstream".unattributed_human()]);
}

#[test]
fn test_ci_github_closed_matching_patch_at_different_position() {
    check_ci_github_wrong_hunk(false);
}

#[test]
fn test_ci_github_sync_matching_patch_at_different_position() {
    check_ci_github_wrong_hunk(true);
}

fn check_ci_github_wrong_hunk(sync: bool) {
    let repo = TestRepo::new();
    setup_main(&repo);
    // Equal textual patches even with context, but the edit is in a
    // different copy of the repeated block.
    let text = |a, b| format!("x\ny\nz\n{a}\nx\ny\nz\nmiddle\nx\ny\nz\n{b}\nx\ny\nz\n");
    let path = repo.path().join("repeated.txt");
    std::fs::write(&path, text("old", "old")).unwrap();
    let stale = repo
        .stage_all_and_commit("repeated lines")
        .unwrap()
        .commit_sha;
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut same = repo.filename("same.txt");
    same.set_contents(crate::lines!["same".ai()]);
    std::fs::write(&path, text("new", "old")).unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "repeated.txt"])
        .unwrap();
    let first = repo.stage_all_and_commit("change").unwrap().commit_sha;
    same.assert_committed_lines(crate::lines!["same".ai()]);
    let mut last = repo.filename("last.txt");
    last.set_contents(crate::lines!["last".ai()]);
    let before = repo
        .stage_all_and_commit_with_env("last", &[("GIT_COMMITTER_DATE", "2026-11-01T12:00:00Z")])
        .unwrap()
        .commit_sha;
    last.assert_committed_lines(crate::lines!["last".ai()]);

    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["commit", "--allow-empty", "-m", "advance"])
        .unwrap();
    let base = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    if sync {
        repo.git_og(&["checkout", "-b", "replacement"]).unwrap();
    }
    // The same author, metadata, added file and textual edit on a different line.
    repo.git_og(&["checkout", &first, "--", "same.txt"])
        .unwrap();
    std::fs::write(&path, text("old", "new")).unwrap();
    repo.git_og(&["add", "repeated.txt"]).unwrap();
    repo.git_og_with_env(
        &["commit", "-C", &first],
        &[("GIT_COMMITTER_DATE", "2026-11-01T23:59:57Z")],
    )
    .unwrap();
    let upstream = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    repo.git_og(&["restore", "--staged", "--worktree", "repeated.txt"])
        .unwrap();
    let landed = "2026-11-02T00:00:00Z";
    repo.git_og_with_env(
        &["commit", "-C", &before],
        &[("GIT_COMMITTER_DATE", landed)],
    )
    .unwrap();
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["branch", "-D", "feature"]).unwrap();
    let (output, _) = if sync {
        github_sync(&repo, base.trim(), &before, tip.trim())
    } else {
        github_event_at(&repo, &stale, &before, None, Some(tip.trim()), Some(landed))
    };
    assert!(
        repo.read_authorship_note(upstream.trim()).is_none(),
        "{output}"
    );
    same.assert_lines_and_blame(crate::lines!["same".unattributed_human()]);
    last.assert_lines_and_blame(crate::lines!["last".ai()]);
}

#[test]
fn test_ci_github_closed_does_not_claim_an_earlier_cherry_pick() {
    check_ci_github_closed_after_cherry_pick(false, None, true);
}

#[test]
fn test_ci_github_closed_same_actor_picked_before_squash() {
    let early = Some("2026-11-01T00:00:00Z");
    check_ci_github_closed_after_cherry_pick(false, early, true);
    // Exactly N-1 upstream commits can also put the reported base right
    // at the boundary of the candidate range.
    check_ci_github_closed_after_cherry_pick(false, early, false);
}

#[test]
fn test_ci_github_closed_same_actor_picked_after_pr_tip() {
    // Both are after the PR was complete; one is just over a minute
    // before the provider's merge, and one is six hours before.
    check_ci_github_closed_after_cherry_pick(false, Some("2026-11-01T23:58:59Z"), true);
    check_ci_github_closed_after_cherry_pick(false, Some("2026-11-01T18:00:00Z"), false);
    check_ci_github_closed_after_cherry_pick(false, Some("2026-11-02T00:01:01Z"), true);
}

#[test]
fn test_ci_github_closed_does_not_flatten_a_merge_into_an_empty_edit() {
    check_ci_github_closed_after_cherry_pick(true, None, true);
}

fn check_ci_github_closed_after_cherry_pick(
    nonlinear: bool,
    picked_at: Option<&str>,
    advance: bool,
) {
    let repo = TestRepo::new();
    let stale = setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut first = repo.filename("first.txt");
    first.set_contents(crate::lines!["first".ai()]);
    let a = repo
        .stage_all_and_commit_with_env("first", &[("GIT_COMMITTER_DATE", "2026-10-31T00:00:00Z")])
        .unwrap()
        .commit_sha;
    first.assert_committed_lines(crate::lines!["first".ai()]);
    if nonlinear {
        // The PR incorporates the history but not the actual side-branch edit.
        repo.git_og(&["reset", "--hard", &stale]).unwrap();
        repo.git_og(&["merge", "--no-ff", "-s", "ours", "-m", "ours", &a])
            .unwrap();
    }
    let mut last = repo.filename("last.txt");
    last.set_contents(crate::lines!["last".ai()]);
    let b = repo
        .stage_all_and_commit_with_env("last", &[("GIT_COMMITTER_DATE", "2026-11-01T12:00:00Z")])
        .unwrap()
        .commit_sha;
    last.assert_committed_lines(crate::lines!["last".ai()]);
    repo.git_og(&["checkout", "main"]).unwrap();
    if advance {
        repo.git_og(&["commit", "--allow-empty", "-m", "advance"])
            .unwrap();
    }
    if nonlinear {
        repo.git_og(&["cherry-pick", &a]).unwrap();
    } else if let Some(time) = picked_at {
        repo.git_og_with_env(&["cherry-pick", &a], &[("GIT_COMMITTER_DATE", time)])
            .unwrap();
    } else {
        repo.git_og_with_env(&["cherry-pick", &a], &[("GIT_COMMITTER_NAME", "Other")])
            .unwrap();
    }
    let picked = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    if nonlinear {
        repo.git_og(&["commit", "--allow-empty", "-C", "feature^"])
            .unwrap();
    }
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    let landed = "2026-11-02T00:00:00Z";
    repo.git_og_with_env(&["commit", "-C", &b], &[("GIT_COMMITTER_DATE", landed)])
        .unwrap();
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["branch", "-D", "feature"]).unwrap();
    if !advance && picked_at == Some("2026-11-01T00:00:00Z") {
        // Even without provider time, a pick older than the finished PR
        // cannot belong to the rebase, despite alignment with the base.
        let notes = repo.git_og(&["rev-parse", "refs/notes/ai"]).unwrap();
        for timestamp in [None, Some("not a clock")] {
            let (output, _) = github_event_at(&repo, &stale, &b, None, Some(tip.trim()), timestamp);
            assert!(
                repo.read_authorship_note(picked.trim()).is_none(),
                "{output}"
            );
            repo.git_og(&["update-ref", "refs/notes/ai", notes.trim()])
                .unwrap();
        }
    }
    let (output, _) = github_event_at(&repo, &stale, &b, None, Some(tip.trim()), Some(landed));
    assert!(output.contains("Detected squash merge"), "{output}");
    assert!(repo.read_authorship_note(picked.trim()).is_none());
    first.assert_lines_and_blame(crate::lines!["first".unattributed_human()]);
    last.assert_lines_and_blame(crate::lines!["last".ai()]);
}

#[test]
fn test_ci_github_closed_stale_rename_keeps_landing_credit() {
    check_ci_github_landing(true, "2026-11-02T00:00:00Z");
}

#[test]
fn test_ci_github_closed_rebase_spanning_three_seconds() {
    check_ci_github_landing(false, "2026-11-01T23:59:57Z");
}

#[test]
fn test_ci_github_closed_rebase_accepts_one_minute_gap() {
    check_ci_github_landing(false, "2026-11-01T23:59:00Z");
}

fn check_ci_github_landing(rename: bool, started: &str) {
    let repo = TestRepo::new();
    let stale = setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut feature = repo.filename("feature.txt");
    feature.set_contents(crate::lines!["feature".ai()]);
    let mut settings = repo.filename("base.txt");
    settings.set_contents(crate::lines!["setting".ai()]);
    repo.stage_all_and_commit("update settings").unwrap();
    feature.assert_committed_lines(crate::lines!["feature".ai()]);
    settings.assert_committed_lines(crate::lines!["setting".ai()]);
    let mut last = repo.filename("last.txt");
    last.set_contents(crate::lines!["last".ai()]);
    let before = repo
        .stage_all_and_commit_with_env("last", &[("GIT_COMMITTER_DATE", "2026-11-01T12:00:00Z")])
        .unwrap()
        .commit_sha;
    last.assert_committed_lines(crate::lines!["last".ai()]);
    repo.git_og(&["checkout", "main"]).unwrap();
    if rename {
        repo.git_og(&["mv", "base.txt", "config.txt"]).unwrap();
    }
    repo.git_og(&["commit", "--allow-empty", "-m", "advance"])
        .unwrap();
    let landed = "2026-11-02T00:00:00Z";
    repo.git_og_with_env(
        &["rebase", "--force-rebase", "main", "feature"],
        &[("GIT_COMMITTER_DATE", started)],
    )
    .unwrap();
    if !rename {
        // Model clock ticks between two replayed commits without sleeping.
        repo.git_og_with_env(
            &["commit", "--amend", "--no-edit"],
            &[("GIT_COMMITTER_DATE", landed)],
        )
        .unwrap();
    }
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--ff-only", "feature"]).unwrap();
    repo.git_og(&["branch", "-d", "feature"]).unwrap();
    let (output, _) = github_event_at(&repo, &stale, &before, None, Some(tip.trim()), Some(landed));
    assert!(output.contains("Detected rebase merge"), "{output}");
    feature.assert_lines_and_blame(crate::lines!["feature".ai()]);
    repo.filename(if rename { "config.txt" } else { "base.txt" })
        .assert_lines_and_blame(crate::lines!["setting".ai()]);
    last.assert_lines_and_blame(crate::lines!["last".ai()]);
}

#[test]
fn test_ci_github_closed_prior_notes_win_on_ambiguous_same_second_pick() {
    let repo = TestRepo::new();
    setup_main(&repo);
    let mut settings = repo.filename("base.txt");
    settings.set_contents(crate::lines!["unchanged settings", "original"]);
    let stale = repo.stage_all_and_commit("settings").unwrap().commit_sha;
    settings.assert_committed_lines(crate::lines!["unchanged settings", "original"]);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    settings.set_contents(crate::lines!["unchanged settings", "setting".ai()]);
    let first = repo
        .stage_all_and_commit("update settings")
        .unwrap()
        .commit_sha;
    settings.assert_committed_lines(crate::lines!["unchanged settings", "setting".ai()]);
    let mut last = repo.filename("last.txt");
    last.set_contents(crate::lines!["last".ai()]);
    let before = repo
        .stage_all_and_commit_with_env("last", &[("GIT_COMMITTER_DATE", "2026-11-01T12:00:00Z")])
        .unwrap()
        .commit_sha;
    last.assert_committed_lines(crate::lines!["last".ai()]);
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["mv", "base.txt", "config.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "rename settings"]).unwrap();
    let landed = "2026-11-02T00:00:00Z";
    let time = &[("GIT_COMMITTER_DATE", landed)];
    repo.git_og_with_env(&["cherry-pick", &first], time)
        .unwrap();
    let upstream = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    // Same actor, edits and clock tick: the object graph alone cannot tell
    // these apart. Existing attribution on the upstream commit must win.
    let mut log = AuthorshipLog::new();
    log.metadata.base_commit_sha = upstream.trim().to_string();
    let original = log.serialize_to_string().unwrap();
    let gitai = GitAiRepository::find_repository_in_path(repo.path().to_str().unwrap()).unwrap();
    write_note(&gitai, upstream.trim(), &original).unwrap();
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    repo.git_og_with_env(&["commit", "-C", &before], time)
        .unwrap();
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["branch", "-D", "feature"]).unwrap();
    let notes = repo.git_og(&["rev-parse", "refs/notes/ai"]).unwrap();
    for timestamp in [None, Some("not a clock"), Some(landed)] {
        repo.git_og(&["update-ref", "refs/notes/ai", notes.trim()])
            .unwrap();
        let (output, _) =
            github_event_at(&repo, &stale, &before, None, Some(tip.trim()), timestamp);
        if timestamp == Some(landed) {
            assert!(output.contains("Detected rebase merge"), "{output}");
        } else {
            assert!(output.contains("Detected squash merge"), "{output}");
        }
        assert_eq!(
            repo.read_authorship_note(upstream.trim()).unwrap().trim(),
            original
        );
        repo.filename("config.txt")
            .assert_lines_and_blame(crate::lines![
                "unchanged settings",
                "setting".unattributed_human()
            ]);
        last.assert_lines_and_blame(crate::lines!["last".ai()]);
    }
}

#[test]
fn test_ci_github_closed_dropped_patch_does_not_claim_different_author() {
    let repo = TestRepo::new();
    let stale = setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut first = repo.filename("first.txt");
    first.set_contents(crate::lines!["first".ai()]);
    let a = repo.stage_all_and_commit("first").unwrap().commit_sha;
    first.assert_committed_lines(crate::lines!["first".ai()]);
    let mut last = repo.filename("last.txt");
    last.set_contents(crate::lines!["last".ai()]);
    let before = repo.stage_all_and_commit("last").unwrap().commit_sha;
    last.assert_committed_lines(crate::lines!["last".ai()]);
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["checkout", &a, "--", "first.txt"]).unwrap();
    let landed = "2026-11-02T00:00:00Z";
    let time = &[("GIT_COMMITTER_DATE", landed)];
    repo.git_og_with_env(
        &["commit", "-C", &a, "--author=Teammate <other@example.com>"],
        time,
    )
    .unwrap();
    let teammate = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og_with_env(&["rebase", "main", "feature"], time)
        .unwrap();
    assert_eq!(repo.git_og(&["rev-parse", "HEAD^"]).unwrap(), teammate);
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--ff-only", "feature"]).unwrap();
    repo.git_og(&["branch", "-d", "feature"]).unwrap();
    let (output, _) = github_event_at(&repo, &stale, &before, None, Some(tip.trim()), Some(landed));
    assert_ci_rewrite_succeeded(&output);
    assert!(repo.read_authorship_note(teammate.trim()).is_none());
    first.assert_lines_and_blame(crate::lines!["first".unattributed_human()]);
    last.assert_lines_and_blame(crate::lines!["last".ai()]);
}

#[test]
fn test_ci_github_dropped_prefix_keeps_unique_survivors_only() {
    check_dropped_prefix(false, false);
}

#[test]
fn test_ci_github_dropped_prefix_needs_unique_exact_edits() {
    check_dropped_prefix(true, false);
    check_dropped_prefix(false, true);
}

fn check_dropped_prefix(repeated: bool, altered: bool) {
    let repo = TestRepo::new();
    let stale = setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut dropped = Vec::new();
    for name in ["first.txt", "next.txt"] {
        let mut file = repo.filename(name);
        file.set_contents(crate::lines![name.ai()]);
        dropped.push((name, repo.stage_all_and_commit(name).unwrap().commit_sha));
        file.assert_committed_lines(crate::lines![name.ai()]);
    }
    let mut flag = repo.filename("base.txt");
    for text in if repeated {
        &["on", "base", "on"][..]
    } else {
        &["on"][..]
    } {
        flag.set_contents(crate::lines![(*text).ai()]);
        repo.stage_all_and_commit(text).unwrap();
        flag.assert_committed_lines(crate::lines![(*text).ai()]);
    }
    let mut last = repo.filename("last.txt");
    last.set_contents(crate::lines!["last".ai()]);
    let before = repo
        .stage_all_and_commit_with_env("last", &[("GIT_COMMITTER_DATE", "2026-11-01T12:00:00Z")])
        .unwrap()
        .commit_sha;
    last.assert_committed_lines(crate::lines!["last".ai()]);
    repo.git_og(&["checkout", "main"]).unwrap();
    let landed = "2026-11-02T00:00:00Z";
    let time = &[("GIT_COMMITTER_DATE", landed)];
    let mut upstream = Vec::new();
    for (name, id) in &dropped {
        repo.git_og(&["checkout", id, "--", name]).unwrap();
        if altered {
            std::fs::write(repo.path().join(name), "different\n").unwrap();
            repo.git_og(&["add", name]).unwrap();
        }
        repo.git_og_with_env(
            &["commit", "-C", id, "--author=Teammate <other@example.com>"],
            time,
        )
        .unwrap();
        upstream.push(
            repo.git_og(&["rev-parse", "HEAD"])
                .unwrap()
                .trim()
                .to_owned(),
        );
    }
    if altered {
        repo.git_og_with_env(
            &["rebase", "--onto", "main", &dropped[1].1, "feature"],
            time,
        )
        .unwrap();
    } else {
        repo.git_og_with_env(&["rebase", "main", "feature"], time)
            .unwrap();
    }
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let earlier = repo.git_og(&["rev-parse", "HEAD^"]).unwrap();
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--ff-only", "feature"]).unwrap();
    repo.git_og(&["branch", "-d", "feature"]).unwrap();
    let notes = repo.git_og(&["rev-parse", "refs/notes/ai"]).unwrap();
    for base in [&stale, &upstream[1]] {
        repo.git_og(&["update-ref", "refs/notes/ai", notes.trim()])
            .unwrap();
        let (output, _) =
            github_event_at(&repo, base, &before, None, Some(tip.trim()), Some(landed));
        for id in &upstream {
            assert!(repo.read_authorship_note(id).is_none(), "{output}");
        }
        last.assert_lines_and_blame(crate::lines!["last".ai()]);
        if repeated || altered {
            assert!(
                repo.read_authorship_note(earlier.trim()).is_none(),
                "{output}"
            );
        } else {
            assert!(output.contains("Detected rebase merge"), "{output}");
            assert_eq!(authorship_files(&repo, tip.trim()), ["last.txt"]);
            flag.assert_lines_and_blame(crate::lines!["on".ai()]);
            for (name, _) in &dropped {
                repo.filename(name)
                    .assert_lines_and_blame(crate::lines![(*name).unattributed_human()]);
            }
        }
    }
}

#[test]
fn test_ci_github_sync_does_not_transfer_whitespace_folded_edits() {
    let repo = TestRepo::new();
    setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut file = repo.filename("string.txt");
    file.set_contents(crate::lines!["a b".ai()]);
    let before = repo.stage_all_and_commit("string").unwrap().commit_sha;
    file.assert_committed_lines(crate::lines!["a b".ai()]);
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["commit", "--allow-empty", "-m", "advance"])
        .unwrap();
    let base = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["rebase", "main", "feature"]).unwrap();
    std::fs::write(repo.path().join("string.txt"), "ab\n").unwrap();
    repo.git_og(&["commit", "--amend", "--no-edit", "-a"])
        .unwrap();
    let after = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let (output, _) = github_sync(&repo, base.trim(), &before, after.trim());
    assert!(output.contains("skipped non-rebase PR sync"), "{output}");
    assert!(repo.read_authorship_note(after.trim()).is_none());
    file.assert_lines_and_blame(crate::lines!["ab".unattributed_human()]);
}

#[test]
fn test_ci_sync_of_identical_edits_does_not_fetch_missing_blobs() {
    check_partial_clone_sync(false, false);
}

#[test]
fn test_ci_local_sync_with_only_origin_main() {
    check_partial_clone_sync(false, true);
}

#[test]
fn test_ci_local_sync_unavailable_event_base_requires_exact_branch_boundary() {
    let repo = TestRepo::new();
    let base = setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut file = repo.filename("feature.txt");
    file.set_contents(crate::lines!["feature".ai()]);
    let old = repo.stage_all_and_commit("feature").unwrap().commit_sha;
    file.assert_committed_lines(crate::lines!["feature".ai()]);
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["commit", "--allow-empty", "-m", "advance"])
        .unwrap();
    let actual = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["rebase", "main", "feature"]).unwrap();
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let missing = "1111111111111111111111111111111111111111";
    let sync = |name: &str, sha: &str| {
        let mut args = vec!["ci", "local", "sync", "--skip-fetch", "--skip-push"];
        args.extend(["--previous-head-sha", &old, "--head-sha", tip.trim()]);
        args.extend(["--base-sha", sha]);
        if !name.is_empty() {
            args.extend(["--base-ref", name]);
        }
        repo.git_ai_command_without_pre_sync_for_test(&args, &[])
            .output()
            .unwrap()
    };
    // A tag, revision expression or missing branch cannot stand in for the base.
    repo.git_og(&["tag", "tag-only", actual.trim()]).unwrap();
    assert!(!sync("absent", missing).status.success());
    let absent = sync("absent", actual.trim());
    assert!(!absent.status.success());
    assert!(String::from_utf8_lossy(&absent.stderr).contains("omit --base-ref"));
    assert!(!sync("tag-only", missing).status.success());
    assert!(!sync("main~0", actual.trim()).status.success());
    assert!(!sync("main", "HEAD^").status.success());

    let other = repo
        .git_og(&["commit-tree", "main^{tree}", "-p", "main", "-m", "newer"])
        .unwrap();
    repo.git_og(&["branch", "newer", other.trim()]).unwrap();
    let result = sync("newer", missing);
    assert!(result.status.success());
    assert!(repo.read_authorship_note(tip.trim()).is_none());

    // for-each-ref also returns descendants. They must not mask the
    // exact origin branch, or a named remote such as team/release.
    for name in ["release/one", "release/two", "team/release/sub"] {
        repo.git_og(&["branch", name, &base]).unwrap();
    }
    for name in ["refs/remotes/origin/release", "refs/remotes/team/release"] {
        repo.git_og(&["update-ref", name, actual.trim()]).unwrap();
    }
    let notes = repo.git_og(&["rev-parse", "refs/notes/ai"]).unwrap();
    for (name, sha) in [
        ("", actual.trim()),
        ("main", missing),
        ("release", actual.trim()),
        ("team/release", actual.trim()),
        ("main", actual.trim()),
    ] {
        if name == "main" && sha == actual.trim() {
            // A shallow boundary below both ranges does not invalidate
            // a proven linear rewrite starting at the actual tip.
            std::fs::write(repo.path().join(".git/shallow"), format!("{base}\n")).unwrap();
        }
        repo.git_og(&["update-ref", "refs/notes/ai", notes.trim()])
            .unwrap();
        let result = sync(name, sha);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(authorship_files(&repo, tip.trim()), ["feature.txt"]);
        file.assert_lines_and_blame(crate::lines!["feature".ai()]);
    }
}

#[test]
fn test_ci_sync_of_different_edits_does_not_fetch_missing_blobs() {
    check_partial_clone_sync(true, false);
}

fn check_partial_clone_sync(different: bool, plain_base: bool) {
    let repo = TestRepo::new();
    setup_main(&repo);
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut file = repo.filename("café.txt");
    file.set_contents(crate::lines!["edit".ai()]);
    let old = repo.stage_all_and_commit("edit").unwrap().commit_sha;
    file.assert_committed_lines(crate::lines!["edit".ai()]);
    repo.git_og(&["branch", "before"]).unwrap();
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["commit", "--allow-empty", "-m", "advance"])
        .unwrap();
    repo.git_og(&["rebase", "main", "feature"]).unwrap();
    if different {
        std::fs::write(repo.path().join("café.txt"), "replacement\n").unwrap();
        repo.git_og(&["commit", "--amend", "--no-edit", "-a"])
            .unwrap();
    }
    let tip = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let clone = tempfile::tempdir().unwrap();
    let dst = clone.path().to_str().unwrap();
    let url = url::Url::from_directory_path(repo.path()).unwrap();
    repo.git_og(&["config", "uploadpack.allowFilter", "true"])
        .unwrap();
    repo.git_og(&[
        "clone",
        "--no-checkout",
        "--filter=blob:none",
        url.as_str(),
        dst,
    ])
    .unwrap();
    repo.git_og(&["-C", dst, "fetch", "origin", "refs/notes/ai:refs/notes/ai"])
        .unwrap();
    let inventory = || {
        repo.git_og(&[
            "-C",
            dst,
            "rev-list",
            "--objects",
            "--missing=print",
            "HEAD",
        ])
        .unwrap()
    };
    let before = inventory();
    assert!(before.lines().any(|l| l.starts_with('?')));
    let mut args = vec![
        "ci",
        "local",
        "sync",
        "--previous-head-sha",
        &old,
        "--head-sha",
        tip.trim(),
        "--base-ref",
        if plain_base { "main" } else { "origin/main" },
        "--skip-fetch-notes",
        "--skip-push",
    ];
    let base = repo
        .git_og(&["-C", dst, "rev-parse", "origin/main"])
        .unwrap();
    if plain_base {
        assert!(
            repo.git_og(&["-C", dst, "rev-parse", "--verify", "refs/heads/main"])
                .is_err()
        );
        args.extend(["--base-sha", base.trim()]);
    }
    let output = repo
        .git_ai_command_without_pre_sync_for_test(&args, &[])
        .current_dir(dst)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(before, inventory());
    if different {
        assert!(String::from_utf8_lossy(&output.stdout).contains("skipped non-rebase PR sync"));
        return;
    }
    let note = repo
        .git_og(&["-C", dst, "notes", "--ref=ai", "show", "HEAD"])
        .unwrap();
    let log = AuthorshipLog::deserialize_from_string(&note).unwrap();
    assert_eq!(log.attestations[0].file_path, "café.txt");
}

#[test]
fn test_ci_local_sync_skips_non_rebase_force_push() {
    let repo = direct_test_repo();

    let mut base_file = repo.filename("base.txt");
    base_file.set_contents(crate::lines!["base content"]);
    repo.stage_all_and_commit("Initial commit").unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();

    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut feature_file = repo.filename("feature.txt");
    feature_file.set_contents(crate::lines!["old ai content".ai()]);
    let previous_head_sha = repo
        .stage_all_and_commit("Add old AI content")
        .unwrap()
        .commit_sha;
    assert!(
        repo.read_authorship_note(&previous_head_sha).is_some(),
        "old PR head should have an authorship note"
    );

    repo.git_og(&["reset", "--hard", "main"]).unwrap();
    feature_file.set_contents(crate::lines!["different force-pushed content"]);
    repo.git_og(&["add", "feature.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "Force-pushed replacement"])
        .unwrap();
    let current_head_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    let output = repo
        .git_ai(&[
            "ci",
            "local",
            "sync",
            "--previous-head-sha",
            previous_head_sha.as_str(),
            "--base-ref",
            "main",
            "--head-sha",
            current_head_sha.as_str(),
            "--skip-fetch-notes",
            "--skip-fetch-sync-refs",
            "--skip-push",
        ])
        .expect("ci local sync should succeed for non-rebase force push");

    assert!(
        output.contains("Local CI (sync): skipped non-rebase PR sync"),
        "Expected non-rebase sync skip, got: {}",
        output
    );
    assert!(
        repo.read_authorship_note(&current_head_sha).is_none(),
        "non-rebase sync must not transfer old authorship to unrelated replacement commit"
    );
}

#[test]
fn test_ci_local_open_pr_rebase_single_commit() {
    use git_ai::authorship::authorship_log_serialization::AuthorshipLog;

    let repo = direct_test_repo();

    let mut base_file = repo.filename("base.txt");
    base_file.set_contents(crate::lines!["base content"]);
    repo.stage_all_and_commit("Initial commit").unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();

    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut feature_file = repo.filename("feature.txt");
    feature_file.set_contents(crate::lines!["ai content".ai()]);
    let previous_head_sha = repo.stage_all_and_commit("Add feature").unwrap().commit_sha;

    repo.git_og(&["checkout", "main"]).unwrap();
    let mut main_file = repo.filename("main_only.txt");
    main_file.set_contents(crate::lines!["main-only content"]);
    repo.git_og(&["add", "main_only.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "Advance main"]).unwrap();
    let base_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["rebase", "main"]).unwrap();
    let current_head_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    assert_ne!(current_head_sha, previous_head_sha);
    assert!(
        repo.read_authorship_note(&current_head_sha).is_none(),
        "bypassed rebase should not pre-create note for the rebased commit"
    );

    let output = repo
        .git_ai(&[
            "ci",
            "local",
            "sync",
            "--previous-head-sha",
            previous_head_sha.as_str(),
            "--base-ref",
            "main",
            "--base-sha",
            base_sha.as_str(),
            "--head-sha",
            current_head_sha.as_str(),
            "--skip-fetch-notes",
            "--skip-push",
        ])
        .expect("ci local sync should succeed");

    assert!(
        output.contains("Local CI (sync): authorship rewritten successfully"),
        "Expected authorship rewritten, got: {}",
        output
    );

    let note = repo
        .read_authorship_note(&current_head_sha)
        .expect("rebased single PR commit should have an authorship note");
    let files: Vec<String> = AuthorshipLog::deserialize_from_string(&note)
        .unwrap()
        .attestations
        .iter()
        .map(|a| a.file_path.clone())
        .collect();
    assert!(
        files.iter().any(|f| f.contains("feature.txt")),
        "rebased single PR commit should reference feature.txt, got: {:?}",
        files
    );
}

#[test]
fn test_ci_local_open_pr_rebase_two_commits() {
    check_ci_local_open_pr_rebase(false);
}

#[test]
fn test_ci_local_open_pr_rebase_with_empty_commit() {
    check_ci_local_open_pr_rebase(true);
}

fn check_ci_local_open_pr_rebase(with_empty_commit: bool) {
    use git_ai::authorship::authorship_log_serialization::AuthorshipLog;

    let repo = direct_test_repo();

    // --- Initial commit on main ---
    let mut base_file = repo.filename("base.txt");
    base_file.set_contents(crate::lines!["base content"]);
    repo.stage_all_and_commit("Initial commit").unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();

    // --- Feature branch: two AI commits touching distinct files ---
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();

    let mut file_a = repo.filename("file_a.txt");
    file_a.set_contents(crate::lines!["ai content in file_a".ai()]);
    let feature_sha1 = repo.stage_all_and_commit("Add file_a").unwrap().commit_sha;

    // Intentionally empty commits survive a rebase but have no patch ID.
    if with_empty_commit {
        repo.git_og(&["commit", "--allow-empty", "-m", "rerun CI"])
            .unwrap();
    }

    let mut file_b = repo.filename("file_b.txt");
    file_b.set_contents(crate::lines!["ai content in file_b".ai()]);
    let feature_sha2 = repo.stage_all_and_commit("Add file_b").unwrap().commit_sha;

    let previous_head_sha = feature_sha2.clone();

    // --- Advance main so the open-PR rebase produces new SHAs ---
    repo.git_og(&["checkout", "main"]).unwrap();
    let mut main_file = repo.filename("main_only.txt");
    main_file.set_contents(crate::lines!["main-only content"]);
    repo.git_og(&["add", "main_only.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "Advance main"]).unwrap();
    let base_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    // --- Rebase the open feature branch onto main, bypassing local hooks ---
    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["rebase", "main"]).unwrap();

    let new_sha2 = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let new_sha1 = repo
        .git_og(&[
            "rev-parse",
            if with_empty_commit {
                "HEAD~2"
            } else {
                "HEAD~1"
            },
        ])
        .unwrap()
        .trim()
        .to_string();

    assert_ne!(
        new_sha1, feature_sha1,
        "open-PR rebase must produce a new SHA for commit 1"
    );
    assert_ne!(
        new_sha2, feature_sha2,
        "open-PR rebase must produce a new SHA for commit 2"
    );
    assert!(
        repo.read_authorship_note(&new_sha1).is_none(),
        "bypassed rebase should not pre-create note for commit 1"
    );
    assert!(
        repo.read_authorship_note(&new_sha2).is_none(),
        "bypassed rebase should not pre-create note for commit 2"
    );

    // --- Run the new open-PR sync command ---
    let output = repo
        .git_ai(&[
            "ci",
            "local",
            "sync",
            "--previous-head-sha",
            previous_head_sha.as_str(),
            "--base-ref",
            "main",
            "--base-sha",
            base_sha.as_str(),
            "--head-sha",
            new_sha2.as_str(),
            "--skip-fetch-notes",
            "--skip-push",
        ])
        .expect("ci local sync should succeed");

    assert!(
        output.contains("Local CI (sync): authorship rewritten successfully"),
        "Expected authorship rewritten, got: {}",
        output
    );

    file_a.assert_lines_and_blame(crate::lines!["ai content in file_a".ai()]);
    file_b.assert_lines_and_blame(crate::lines!["ai content in file_b".ai()]);

    // --- Verify each rebased open-PR commit carries notes for its own file ---
    let note1 = repo
        .read_authorship_note(&new_sha1)
        .expect("rebased PR commit 1 should have an authorship note");
    let note2 = repo
        .read_authorship_note(&new_sha2)
        .expect("rebased PR commit 2 should have an authorship note");

    let files1: Vec<String> = AuthorshipLog::deserialize_from_string(&note1)
        .unwrap()
        .attestations
        .iter()
        .map(|a| a.file_path.clone())
        .collect();
    let files2: Vec<String> = AuthorshipLog::deserialize_from_string(&note2)
        .unwrap()
        .attestations
        .iter()
        .map(|a| a.file_path.clone())
        .collect();

    assert!(
        files1.iter().any(|f| f.contains("file_a")),
        "rebased PR commit 1 should reference file_a.txt, got: {:?}",
        files1
    );
    assert!(
        !files1.iter().any(|f| f.contains("file_b")),
        "rebased PR commit 1 should not reference file_b.txt, got: {:?}",
        files1
    );
    assert!(
        files2.iter().any(|f| f.contains("file_b")),
        "rebased PR commit 2 should reference file_b.txt, got: {:?}",
        files2
    );
    assert!(
        !files2.iter().any(|f| f.contains("file_a")),
        "rebased PR commit 2 should not reference file_a.txt, got: {:?}",
        files2
    );
}

#[test]
fn test_ci_local_merge_squash_on_linear_main_does_not_note_base_commits() {
    check_ci_squash_on_linear_main(false, false);
}

#[test]
fn test_ci_local_merge_squash_with_stale_base() {
    check_ci_squash_on_linear_main(true, false);
}

#[test]
fn test_ci_stale_squash_with_empty_pr_commit() {
    check_ci_squash_on_linear_main(true, true);
}

fn check_ci_squash_on_linear_main(stale_base: bool, empty: bool) {
    let repo = direct_test_repo();
    repo.git_og(&["config", "user.name", "Test User"]).unwrap();
    repo.git_og(&["config", "user.email", "test@example.com"])
        .unwrap();

    // B0: initial commit on main (raw git -> no authorship note)
    std::fs::write(repo.path().join("base.txt"), "base content\n").unwrap();
    repo.git_og(&["add", "-A"]).unwrap();
    repo.git_og(&["commit", "-m", "B0 initial"]).unwrap();
    repo.git_og(&["branch", "-M", "main"]).unwrap();
    let b0_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    // B1, B2, B3: teammate commits on main, NOT using the wrapper (no notes)
    for i in 1..=3 {
        std::fs::write(
            repo.path().join(format!("teammate{i}.txt")),
            format!("teammate change {i}\n"),
        )
        .unwrap();
        repo.git_og(&["add", "-A"]).unwrap();
        repo.git_og(&["commit", "-m", &format!("B{i} teammate change")])
            .unwrap();
    }
    let b2_sha = repo
        .git_og(&["rev-parse", "HEAD~1"])
        .unwrap()
        .trim()
        .to_string();
    let b3_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    let b1 = repo.git_og(&["rev-parse", "HEAD~2"]).unwrap();
    repo.git_og(&["notes", "--ref=ai", "add", "-m", "existing note", b1.trim()])
        .unwrap();

    // feature branch off B0 with 3 AI commits (each gets a note via the wrapper)
    repo.git_og(&["checkout", "-b", "feature", &b0_sha])
        .unwrap();
    if empty {
        repo.git_og(&["commit", "--allow-empty", "-m", "rerun CI"])
            .unwrap();
    }
    let files = ["a.txt", "b.txt", "c.txt"];
    for file in files {
        let mut feature = repo.filename(file);
        feature.set_contents(crate::lines![file.ai()]);
        repo.stage_all_and_commit(file).unwrap();
        feature.assert_lines_and_blame(crate::lines![file.ai()]);
    }
    let head_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let squash_sha = squash_feature_with_raw_git(&repo, "Squash merge feature (#PR)");

    // Bare origin so `ci local merge` can push authorship
    let origin_dir = tempfile::tempdir().unwrap();
    let origin_path = origin_dir.path().join("origin.git");
    repo.git_og(&[
        "clone",
        "--bare",
        repo.path().to_str().unwrap(),
        origin_path.to_str().unwrap(),
    ])
    .unwrap();
    repo.git_og(&["remote", "add", "origin", origin_path.to_str().unwrap()])
        .unwrap();

    repo.git_og(&["config", "log.abbrevCommit", "true"])
        .unwrap();
    // Run the real CLI exactly as CI would after a squash merge
    let output = repo
        .git_ai(&[
            "ci",
            "local",
            "merge",
            "--merge-commit-sha",
            squash_sha.as_str(),
            "--head-ref",
            "feature",
            "--head-sha",
            head_sha.as_str(),
            "--base-ref",
            "main",
            "--base-sha",
            if stale_base { &b0_sha } else { &b3_sha },
            "--skip-fetch-notes",
            "--skip-fetch-base",
        ])
        .expect("ci local merge should succeed");

    assert!(
        output.contains("authorship rewritten successfully"),
        "expected authorship rewritten, got: {output}"
    );

    assert!(output.contains("Detected squash merge"), "{output}");
    assert_eq!(
        repo.git_og(&["notes", "--ref=ai", "show", b1.trim()])
            .unwrap()
            .trim(),
        "existing note"
    );
    for file in files {
        repo.filename(file)
            .assert_lines_and_blame(crate::lines![file.ai()]);
    }
    assert!(
        repo.read_authorship_note(&squash_sha).is_some(),
        "squash commit S ({squash_sha}) should receive the rewritten authorship note"
    );
    assert!(
        repo.read_authorship_note(&b2_sha).is_none(),
        "#1473 regression: unrelated base commit B2 ({b2_sha}) must not receive a note"
    );
    assert!(
        repo.read_authorship_note(&b3_sha).is_none(),
        "#1473 regression: unrelated base commit B3 ({b3_sha}) must not receive a note"
    );
}

#[test]
fn test_ci_local_rebase_merge_with_abbreviated_merge_sha() {
    let repo = direct_test_repo();

    // --- Initial commit on main ---
    let mut base_file = repo.filename("base.txt");
    base_file.set_contents(crate::lines!["base content"]);
    repo.stage_all_and_commit("Initial commit").unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();
    let base_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    // --- Feature branch: two commits touching different files ---
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    let mut file_a = repo.filename("file_a.txt");
    file_a.set_contents(crate::lines!["ai content in file_a".ai()]);
    let _feature_sha1 = repo.stage_all_and_commit("Add file_a").unwrap().commit_sha;
    let mut file_b = repo.filename("file_b.txt");
    file_b.set_contents(crate::lines!["ai content in file_b".ai()]);
    let feature_sha2 = repo.stage_all_and_commit("Add file_b").unwrap().commit_sha;

    // --- Advance main so the rebase produces new commit SHAs ---
    repo.git_og(&["checkout", "main"]).unwrap();
    let mut main_file = repo.filename("main_only.txt");
    main_file.set_contents(crate::lines!["main-only content"]);
    repo.git_og(&["add", "main_only.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "Advance main"]).unwrap();

    // --- Rebase feature onto main (bypassing the local hook), then ff main ---
    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["rebase", "main"]).unwrap();
    let new_sha2 = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let new_sha1 = repo
        .git_og(&["rev-parse", "HEAD~1"])
        .unwrap()
        .trim()
        .to_string();
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--ff-only", "feature"]).unwrap();

    // --- Bare origin so push_authorship inside CiContext can succeed ---
    let origin_dir = tempfile::tempdir().unwrap();
    let origin_path = origin_dir.path().join("origin.git");
    repo.git_og(&[
        "clone",
        "--bare",
        repo.path().to_str().unwrap(),
        origin_path.to_str().unwrap(),
    ])
    .unwrap();
    repo.git_og(&["remote", "add", "origin", origin_path.to_str().unwrap()])
        .unwrap();

    // --- Run `ci local merge` with an ABBREVIATED merge-commit-sha ---
    let abbreviated_merge_sha = &new_sha2[..12];
    let output = repo
        .git_ai(&[
            "ci",
            "local",
            "merge",
            "--merge-commit-sha",
            abbreviated_merge_sha,
            "--head-ref",
            "feature",
            "--head-sha",
            feature_sha2.as_str(),
            "--base-ref",
            "main",
            "--base-sha",
            base_sha.as_str(),
            "--skip-fetch-notes",
            "--skip-fetch-base",
        ])
        .expect("ci local merge should succeed");

    assert!(
        output.contains("authorship rewritten successfully"),
        "expected authorship rewritten, got: {output}"
    );

    // --- Each rebased commit must still carry its own note (rebase path kept) ---
    let note1 = repo
        .read_authorship_note(&new_sha1)
        .expect("rebased commit 1 should have a note (rebase must not be misclassified as squash)");
    let note2 = repo
        .read_authorship_note(&new_sha2)
        .expect("rebased commit 2 should have a note");

    let files = |note: &str| -> Vec<String> {
        AuthorshipLog::deserialize_from_string(note)
            .unwrap()
            .attestations
            .iter()
            .map(|a| a.file_path.clone())
            .collect()
    };
    let files1 = files(&note1);
    let files2 = files(&note2);

    assert!(
        files1.iter().any(|f| f.contains("file_a")) && !files1.iter().any(|f| f.contains("file_b")),
        "rebased commit 1 should reference only file_a.txt, got: {files1:?}"
    );
    assert!(
        files2.iter().any(|f| f.contains("file_b")) && !files2.iter().any(|f| f.contains("file_a")),
        "rebased commit 2 should reference only file_b.txt, got: {files2:?}"
    );
}

/// Verify that `git-ai ci local merge` correctly pairs original commits with
/// their rebased counterparts (oldest-first) after a real `git rebase`.
///
/// Creates a two-commit feature branch (commit 1 → file_a.txt, commit 2 →
/// file_b.txt), advances main by one commit so the rebase produces genuinely
/// new SHAs, then rebases the feature branch onto main via plain `git rebase`
/// (bypassing the local hook).  After fast-forwarding main, the test invokes
/// `git-ai ci local merge` exactly as CI would and checks that:
///
/// - The first rebased commit's authorship note references only file_a.txt
/// - The second rebased commit's authorship note references only file_b.txt
///
/// Before the `.reverse()` fix in `ci_context.rs` the pairing was inverted:
/// original_commits came back newest-first from `CommitRange::all_commits()`
/// while new_commits were oldest-first, so each note landed on the wrong commit.
#[test]
fn test_ci_local_rebase_merge_two_commits() {
    use git_ai::authorship::authorship_log_serialization::AuthorshipLog;

    let repo = direct_test_repo();

    // --- Initial commit on main ---
    let mut base_file = repo.filename("base.txt");
    base_file.set_contents(crate::lines!["base content"]);
    repo.stage_all_and_commit("Initial commit").unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();
    let base_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    // --- Feature branch: two commits touching different files ---
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();

    let mut file_a = repo.filename("file_a.txt");
    file_a.set_contents(crate::lines!["ai content in file_a".ai()]);
    let feature_sha1 = repo.stage_all_and_commit("Add file_a").unwrap().commit_sha;

    let mut file_b = repo.filename("file_b.txt");
    file_b.set_contents(crate::lines!["ai content in file_b".ai()]);
    let feature_sha2 = repo.stage_all_and_commit("Add file_b").unwrap().commit_sha;

    // --- Advance main so the rebase produces new commit SHAs ---
    repo.git_og(&["checkout", "main"]).unwrap();
    let mut main_file = repo.filename("main_only.txt");
    main_file.set_contents(crate::lines!["main-only content"]);
    repo.git_og(&["add", "main_only.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "Advance main"]).unwrap();

    // --- Rebase feature onto main, bypassing the local rebase hook ---
    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["rebase", "main"]).unwrap();

    let new_sha2 = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let new_sha1 = repo
        .git_og(&["rev-parse", "HEAD~1"])
        .unwrap()
        .trim()
        .to_string();

    assert_ne!(
        new_sha1, feature_sha1,
        "rebase must produce a new SHA for commit 1"
    );
    assert_ne!(
        new_sha2, feature_sha2,
        "rebase must produce a new SHA for commit 2"
    );

    // --- Fast-forward main to the rebased feature HEAD ---
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--ff-only", "feature"]).unwrap();

    // --- Bare clone so push_authorship("origin") inside CiContext can succeed ---
    let origin_dir = tempfile::tempdir().unwrap();
    let origin_path = origin_dir.path().join("origin.git");
    repo.git_og(&[
        "clone",
        "--bare",
        repo.path().to_str().unwrap(),
        origin_path.to_str().unwrap(),
    ])
    .unwrap();
    repo.git_og(&["remote", "add", "origin", origin_path.to_str().unwrap()])
        .unwrap();

    // --- Run the local CI command as CI would after a rebase merge ---
    let output = repo
        .git_ai(&[
            "ci",
            "local",
            "merge",
            "--merge-commit-sha",
            new_sha2.as_str(),
            "--head-ref",
            "feature",
            "--head-sha",
            feature_sha2.as_str(),
            "--base-ref",
            "main",
            "--base-sha",
            base_sha.as_str(),
            "--skip-fetch-notes",
            "--skip-fetch-base",
        ])
        .expect("ci local merge should succeed");

    assert!(
        output.contains("authorship rewritten successfully"),
        "Expected authorship rewritten, got: {}",
        output
    );

    // --- Verify each rebased commit carries notes for its own file only ---
    let note1 = repo
        .read_authorship_note(&new_sha1)
        .expect("rebased commit 1 should have an authorship note");
    let note2 = repo
        .read_authorship_note(&new_sha2)
        .expect("rebased commit 2 should have an authorship note");

    let files1: Vec<String> = AuthorshipLog::deserialize_from_string(&note1)
        .unwrap()
        .attestations
        .iter()
        .map(|a| a.file_path.clone())
        .collect();
    let files2: Vec<String> = AuthorshipLog::deserialize_from_string(&note2)
        .unwrap()
        .attestations
        .iter()
        .map(|a| a.file_path.clone())
        .collect();

    assert!(
        files1.iter().any(|f| f.contains("file_a")),
        "rebased commit 1 should reference file_a.txt, got: {:?}",
        files1
    );
    assert!(
        !files1.iter().any(|f| f.contains("file_b")),
        "COMMIT ORDER BUG: rebased commit 1 references file_b (newest-first pairing). Got: {:?}",
        files1
    );
    assert!(
        files2.iter().any(|f| f.contains("file_b")),
        "rebased commit 2 should reference file_b.txt, got: {:?}",
        files2
    );
    assert!(
        !files2.iter().any(|f| f.contains("file_a")),
        "COMMIT ORDER BUG: rebased commit 2 references file_a (newest-first pairing). Got: {:?}",
        files2
    );
}

/// Three-commit variant of `test_ci_local_rebase_merge_two_commits`.
///
/// Each of the three original commits touches a distinct file (file_a / file_b /
/// file_c).  After rebasing onto an advanced main and running
/// `git-ai ci local merge`, every rebased commit must carry the note for its
/// own file and none of the others.  This catches both full inversions
/// (first↔last) and off-by-one shifts in the positional pairing.
#[test]
fn test_ci_local_rebase_merge_three_commits() {
    use git_ai::authorship::authorship_log_serialization::AuthorshipLog;

    let repo = direct_test_repo();

    // --- Initial commit on main ---
    let mut base_file = repo.filename("base.txt");
    base_file.set_contents(crate::lines!["base content"]);
    repo.stage_all_and_commit("Initial commit").unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();
    let base_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    // --- Feature branch: three commits touching distinct files ---
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();

    let mut file_a = repo.filename("file_a.txt");
    file_a.set_contents(crate::lines!["ai content in file_a".ai()]);
    let feature_sha1 = repo.stage_all_and_commit("Add file_a").unwrap().commit_sha;

    let mut file_b = repo.filename("file_b.txt");
    file_b.set_contents(crate::lines!["ai content in file_b".ai()]);
    let feature_sha2 = repo.stage_all_and_commit("Add file_b").unwrap().commit_sha;

    let mut file_c = repo.filename("file_c.txt");
    file_c.set_contents(crate::lines!["ai content in file_c".ai()]);
    let feature_sha3 = repo.stage_all_and_commit("Add file_c").unwrap().commit_sha;

    // --- Advance main so the rebase produces new commit SHAs ---
    repo.git_og(&["checkout", "main"]).unwrap();
    let mut main_file = repo.filename("main_only.txt");
    main_file.set_contents(crate::lines!["main-only content"]);
    repo.git_og(&["add", "main_only.txt"]).unwrap();
    repo.git_og(&["commit", "-m", "Advance main"]).unwrap();

    // --- Rebase feature onto main, bypassing the local rebase hook ---
    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["rebase", "main"]).unwrap();

    let new_sha3 = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();
    let new_sha2 = repo
        .git_og(&["rev-parse", "HEAD~1"])
        .unwrap()
        .trim()
        .to_string();
    let new_sha1 = repo
        .git_og(&["rev-parse", "HEAD~2"])
        .unwrap()
        .trim()
        .to_string();

    assert_ne!(
        new_sha1, feature_sha1,
        "rebase must produce a new SHA for commit 1"
    );
    assert_ne!(
        new_sha2, feature_sha2,
        "rebase must produce a new SHA for commit 2"
    );
    assert_ne!(
        new_sha3, feature_sha3,
        "rebase must produce a new SHA for commit 3"
    );

    // --- Fast-forward main to the rebased feature HEAD ---
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--ff-only", "feature"]).unwrap();

    // --- Bare clone so push_authorship("origin") inside CiContext can succeed ---
    let origin_dir = tempfile::tempdir().unwrap();
    let origin_path = origin_dir.path().join("origin.git");
    repo.git_og(&[
        "clone",
        "--bare",
        repo.path().to_str().unwrap(),
        origin_path.to_str().unwrap(),
    ])
    .unwrap();
    repo.git_og(&["remote", "add", "origin", origin_path.to_str().unwrap()])
        .unwrap();

    // --- Run the local CI command as CI would after a rebase merge ---
    let output = repo
        .git_ai(&[
            "ci",
            "local",
            "merge",
            "--merge-commit-sha",
            new_sha3.as_str(),
            "--head-ref",
            "feature",
            "--head-sha",
            feature_sha3.as_str(),
            "--base-ref",
            "main",
            "--base-sha",
            base_sha.as_str(),
            "--skip-fetch-notes",
            "--skip-fetch-base",
        ])
        .expect("ci local merge should succeed");

    assert!(
        output.contains("authorship rewritten successfully"),
        "Expected authorship rewritten, got: {}",
        output
    );

    // --- Verify each rebased commit carries notes for its own file only ---
    let note1 = repo
        .read_authorship_note(&new_sha1)
        .expect("rebased commit 1 should have an authorship note");
    let note2 = repo
        .read_authorship_note(&new_sha2)
        .expect("rebased commit 2 should have an authorship note");
    let note3 = repo
        .read_authorship_note(&new_sha3)
        .expect("rebased commit 3 should have an authorship note");

    let files = |note: &str| -> Vec<String> {
        AuthorshipLog::deserialize_from_string(note)
            .unwrap()
            .attestations
            .iter()
            .map(|a| a.file_path.clone())
            .collect()
    };

    let files1 = files(&note1);
    let files2 = files(&note2);
    let files3 = files(&note3);

    // Commit 1 → file_a only
    assert!(
        files1.iter().any(|f| f.contains("file_a")),
        "rebased commit 1 should reference file_a.txt, got: {:?}",
        files1
    );
    assert!(
        !files1
            .iter()
            .any(|f| f.contains("file_b") || f.contains("file_c")),
        "COMMIT ORDER BUG: rebased commit 1 references wrong file. Got: {:?}",
        files1
    );

    // Commit 2 → file_b only
    assert!(
        files2.iter().any(|f| f.contains("file_b")),
        "rebased commit 2 should reference file_b.txt, got: {:?}",
        files2
    );
    assert!(
        !files2
            .iter()
            .any(|f| f.contains("file_a") || f.contains("file_c")),
        "COMMIT ORDER BUG: rebased commit 2 references wrong file. Got: {:?}",
        files2
    );

    // Commit 3 → file_c only
    assert!(
        files3.iter().any(|f| f.contains("file_c")),
        "rebased commit 3 should reference file_c.txt, got: {:?}",
        files3
    );
    assert!(
        !files3
            .iter()
            .any(|f| f.contains("file_a") || f.contains("file_b")),
        "COMMIT ORDER BUG: rebased commit 3 references wrong file. Got: {:?}",
        files3
    );
}

/// Squash merge where the feature branch mixes human and AI lines. The CI
/// rewrite must split attribution by author across the single squashed commit.
/// (Originally exercised the removed `rewrite_authorship_after_squash_or_rebase`
/// engine directly; now driven through the real `git-ai ci local merge` CLI.)
#[test]
fn test_ci_squash_merge_mixed_content() {
    let repo = direct_test_repo();
    let mut file = repo.filename("mixed.js");

    // Initial commit on main.
    file.set_contents(crate::lines!["// Base code", "const base = 1;"]);
    let base_sha = repo
        .stage_all_and_commit("Initial commit")
        .unwrap()
        .commit_sha;
    repo.git(&["branch", "-M", "main"]).unwrap();

    // Feature branch: known-human comment, AI code, known-human comment.
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.set_contents(crate::lines![
        "// Base code".human(),
        "const base = 1;".human(),
        "// Human comment".human(),
        "// AI generated function".ai(),
        "function aiHelper() {".ai(),
        "  return true;".ai(),
        "}".ai(),
        "// Another human comment".human()
    ]);
    let head_sha = repo
        .stage_all_and_commit("Add mixed content")
        .unwrap()
        .commit_sha;

    // CI squash merge: a single new commit on main with the squashed content.
    let merge_sha = squash_feature_with_raw_git(&repo, "Merge feature via squash");
    let output = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);
    assert_ci_rewrite_succeeded(&output);

    // The squashed commit splits attribution by author: known-human lines stay
    // human and the AI block stays AI.
    file.assert_lines_and_blame(crate::lines![
        "// Base code".human(),
        "const base = 1;".human(),
        "// Human comment".human(),
        "// AI generated function".ai(),
        "function aiHelper() {".ai(),
        "  return true;".ai(),
        "}".ai(),
        "// Another human comment".human()
    ]);
}

/// Squash merge where the feature's source commits carry notes but no AI
/// attestations (human-only change): the squashed commit must end up with no AI
/// prompts. Originally exercised the removed engine directly.
#[test]
fn test_ci_squash_merge_empty_notes_preserved() {
    let repo = direct_test_repo();
    let mut file = repo.filename("feature.txt");

    file.set_contents(crate::lines!["base"]);
    let base_sha = repo
        .stage_all_and_commit("Initial commit")
        .unwrap()
        .commit_sha;
    repo.git(&["branch", "-M", "main"]).unwrap();

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.set_contents(crate::lines!["base", "human change"]);
    let head_sha = repo
        .stage_all_and_commit("Human change")
        .unwrap()
        .commit_sha;

    let merge_sha = squash_feature_with_raw_git(&repo, "Merge feature via squash");
    let _ = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);

    // Human-only squash: if a note exists it must carry no AI prompts.
    if let Some(note) = repo.read_authorship_note(&merge_sha) {
        let log = AuthorshipLog::deserialize_from_string(&note).unwrap();
        assert!(
            log.metadata.prompts.is_empty(),
            "human-only squash merge must not produce AI prompts, got: {:?}",
            log.metadata.prompts
        );
    }
}

/// Squash merge where extra lines are added during the merge (conflict
/// resolution / manual tweaks): AI lines stay AI, manually-added lines are
/// untracked human. Originally exercised the removed engine directly.
#[test]
fn test_ci_squash_merge_with_manual_changes() {
    let repo = direct_test_repo();
    let mut file = repo.filename("config.js");

    file.set_contents(crate::lines!["const config = {", "  version: 1", "};"]);
    let base_sha = repo
        .stage_all_and_commit("Initial commit")
        .unwrap()
        .commit_sha;
    repo.git(&["branch", "-M", "main"]).unwrap();

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.set_contents(crate::lines![
        "const config = {",
        "  version: 1,",
        "  // AI added feature flag".ai(),
        "  enableAI: true".ai(),
        "};"
    ]);
    let head_sha = repo
        .stage_all_and_commit("Add AI config")
        .unwrap()
        .commit_sha;

    // Squash onto main, then add manual lines before the CI rewrite runs.
    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    file.set_contents(crate::lines![
        "const config = {",
        "  version: 1,",
        "  // AI added feature flag",
        "  enableAI: true,",
        "  // Manual addition during merge",
        "  production: false",
        "};"
    ]);
    repo.git_og(&["add", "-A"]).unwrap();
    repo.git_og(&["commit", "-m", "Merge feature via squash with tweaks"])
        .unwrap();
    let merge_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    let output = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);
    assert_ci_rewrite_succeeded(&output);

    // New-logic behavior (content-based reconciliation): only the AI line whose
    // committed content is byte-identical to the AI checkpoint keeps AI
    // attribution. `enableAI: true,` gained a trailing comma during the squash,
    // so its committed content differs from the AI-authored `enableAI: true` and
    // it is attributed to the committer (human) -- along with the manually-added
    // lines. (The removed engine attributed `enableAI: true,` to AI; this is the
    // intended tightening under the rewrite.)
    file.assert_lines_and_blame(crate::lines![
        "const config = {".human(),
        "  version: 1,".human(),
        "  // AI added feature flag".ai(),
        "  enableAI: true,".human(),
        "  // Manual addition during merge".human(),
        "  production: false".human(),
        "};".human()
    ]);
}

/// Multi-commit feature (AI + AI + human) squashed into one merge commit: the
/// squashed commit splits attribution across authors. Originally exercised the
/// removed engine directly.
#[test]
fn test_ci_rebase_merge_multiple_commits() {
    let repo = direct_test_repo();
    let mut file = repo.filename("app.js");

    file.set_contents(crate::lines!["// App v1", ""]);
    let base_sha = repo
        .stage_all_and_commit("Initial commit")
        .unwrap()
        .commit_sha;
    repo.git(&["branch", "-M", "main"]).unwrap();

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.insert_at(
        1,
        crate::lines!["// AI function 1".ai(), "function ai1() { }".ai()],
    );
    repo.stage_all_and_commit("Add AI function 1").unwrap();
    file.insert_at(
        3,
        crate::lines!["// AI function 2".ai(), "function ai2() { }".ai()],
    );
    repo.stage_all_and_commit("Add AI function 2").unwrap();
    file.insert_at(
        5,
        crate::lines!["// Human function", "function human() { }"],
    );
    let head_sha = repo
        .stage_all_and_commit("Add human function")
        .unwrap()
        .commit_sha;

    let merge_sha = squash_feature_with_raw_git(&repo, "Merge feature branch (squashed)");
    let output = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);
    assert_ci_rewrite_succeeded(&output);

    file.assert_lines_and_blame(crate::lines![
        "// App v1".human(),
        "// AI function 1".ai(),
        "function ai1() { }".ai(),
        "// AI function 2".ai(),
        "function ai2() { }".ai(),
        "// Human function".human(),
        "function human() { }".human()
    ]);
}

/// Standard-human variant of `test_ci_squash_merge_basic`: original lines are
/// untracked human (checkpoint `human`) rather than known-human.
#[test]
fn test_ci_squash_merge_basic_standard_human() {
    let repo = direct_test_repo();
    let mut file = repo.filename("feature.js");

    file.set_contents(crate::lines![
        "// Original code".unattributed_human(),
        "function original() {}".unattributed_human()
    ]);
    let base_sha = repo
        .stage_all_and_commit("Initial commit")
        .unwrap()
        .commit_sha;
    repo.git(&["branch", "-M", "main"]).unwrap();

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.insert_at(
        2,
        crate::lines![
            "// AI added function".ai(),
            "function aiFeature() {".ai(),
            "  return 'ai code';".ai(),
            "}".ai()
        ],
    );
    let head_sha = repo
        .stage_all_and_commit("Add AI feature")
        .unwrap()
        .commit_sha;

    let merge_sha = squash_feature_with_raw_git(&repo, "Merge feature via squash");
    let output = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);
    assert_ci_rewrite_succeeded(&output);

    file.assert_lines_and_blame(crate::lines![
        "// Original code".unattributed_human(),
        "function original() {}".ai(),
        "// AI added function".ai(),
        "function aiFeature() {".ai(),
        "  return 'ai code';".ai(),
        "}".ai()
    ]);
}

/// Legacy/untracked variant of `test_ci_squash_merge_mixed_content`.
#[test]
fn test_ci_squash_merge_mixed_content_standard_human() {
    let repo = direct_test_repo();
    let mut file = repo.filename("mixed.js");

    file.set_contents(crate::lines![
        "// Base code".unattributed_human(),
        "const base = 1;".unattributed_human()
    ]);
    let base_sha = repo
        .stage_all_and_commit("Initial commit")
        .unwrap()
        .commit_sha;
    repo.git(&["branch", "-M", "main"]).unwrap();

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.insert_at(
        2,
        crate::lines![
            "// Untracked comment".unattributed_human(),
            "// AI generated function".ai(),
            "function aiHelper() {".ai(),
            "  return true;".ai(),
            "}".ai(),
            "// Another untracked comment".unattributed_human()
        ],
    );
    let head_sha = repo
        .stage_all_and_commit("Add mixed content")
        .unwrap()
        .commit_sha;

    let merge_sha = squash_feature_with_raw_git(&repo, "Merge feature via squash");
    let output = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);
    assert_ci_rewrite_succeeded(&output);

    file.assert_lines_and_blame(crate::lines![
        "// Base code".unattributed_human(),
        "const base = 1;".ai(),
        "// Untracked comment".ai(),
        "// AI generated function".ai(),
        "function aiHelper() {".ai(),
        "  return true;".ai(),
        "}".ai(),
        "// Another untracked comment".ai()
    ]);
}

/// Standard-human variant of `test_ci_squash_merge_with_manual_changes`.
#[test]
fn test_ci_squash_merge_with_manual_changes_standard_human() {
    let repo = direct_test_repo();
    let mut file = repo.filename("config.js");

    file.set_contents(crate::lines![
        "const config = {".unattributed_human(),
        "  version: 1".unattributed_human(),
        "};".unattributed_human()
    ]);
    let base_sha = repo
        .stage_all_and_commit("Initial commit")
        .unwrap()
        .commit_sha;
    repo.git(&["branch", "-M", "main"]).unwrap();

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.set_contents(crate::lines![
        "const config = {".unattributed_human(),
        "  version: 1,".ai(),
        "  // AI added feature flag".ai(),
        "  enableAI: true".ai(),
        "};".unattributed_human()
    ]);
    let head_sha = repo
        .stage_all_and_commit("Add AI config")
        .unwrap()
        .commit_sha;

    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    file.set_contents(crate::lines![
        "const config = {".unattributed_human(),
        "  version: 1,".ai(),
        "  // AI added feature flag".unattributed_human(),
        "  enableAI: true,".unattributed_human(),
        "  // Manual addition during merge".unattributed_human(),
        "  production: false".unattributed_human(),
        "};".unattributed_human()
    ]);
    repo.git_og(&["add", "-A"]).unwrap();
    repo.git_og(&["commit", "-m", "Merge feature via squash with tweaks"])
        .unwrap();
    let merge_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    let output = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);
    assert_ci_rewrite_succeeded(&output);

    // Same new-logic tightening as test_ci_squash_merge_with_manual_changes:
    // `enableAI: true,` gained a trailing comma during the squash, so its
    // committed content differs from the AI checkpoint and it falls back to
    // untracked human. The leading untracked `version` line is recovered as
    // part of the AI edge.
    file.assert_lines_and_blame(crate::lines![
        "const config = {".unattributed_human(),
        "  version: 1,".ai(),
        "  // AI added feature flag".ai(),
        "  enableAI: true,".unattributed_human(),
        "  // Manual addition during merge".unattributed_human(),
        "  production: false".unattributed_human(),
        "};".unattributed_human()
    ]);
}

/// Standard-human variant of `test_ci_rebase_merge_multiple_commits`.
#[test]
fn test_ci_rebase_merge_multiple_commits_standard_human() {
    let repo = direct_test_repo();
    let mut file = repo.filename("app.js");

    file.set_contents(crate::lines![
        "// App v1".unattributed_human(),
        "".unattributed_human()
    ]);
    let base_sha = repo
        .stage_all_and_commit("Initial commit")
        .unwrap()
        .commit_sha;
    repo.git(&["branch", "-M", "main"]).unwrap();

    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.insert_at(
        1,
        crate::lines!["// AI function 1".ai(), "function ai1() { }".ai()],
    );
    repo.stage_all_and_commit("Add AI function 1").unwrap();
    file.insert_at(
        3,
        crate::lines!["// AI function 2".ai(), "function ai2() { }".ai()],
    );
    repo.stage_all_and_commit("Add AI function 2").unwrap();
    file.insert_at(
        5,
        crate::lines![
            "// Human function".unattributed_human(),
            "function human() { }".unattributed_human()
        ],
    );
    let head_sha = repo
        .stage_all_and_commit("Add human function")
        .unwrap()
        .commit_sha;

    let merge_sha = squash_feature_with_raw_git(&repo, "Merge feature branch (squashed)");
    let output = run_ci_local_merge(&repo, &merge_sha, &head_sha, &base_sha);
    assert_ci_rewrite_succeeded(&output);

    file.assert_lines_and_blame(crate::lines![
        "// App v1".unattributed_human(),
        "// AI function 1".ai(),
        "function ai1() { }".ai(),
        "// AI function 2".ai(),
        "function ai2() { }".ai(),
        "// Human function".unattributed_human(),
        "function human() { }".unattributed_human()
    ]);
}

/// Regression test for #1473: a squash merge of a multi-commit PR onto a *linear*
/// main branch must not be misclassified as a rebase merge and pollute unrelated
/// base commits. Drives `CiContext::run_with_options` directly (still supported).
#[test]
fn test_ci_squash_merge_not_misclassified_as_rebase_on_linear_main() {
    use git_ai::ci::ci_context::{CiContext, CiEvent, CiRunOptions};

    let repo = direct_test_repo();
    repo.git_og(&["config", "user.name", "Test User"]).unwrap();
    repo.git_og(&["config", "user.email", "test@example.com"])
        .unwrap();

    // B0: initial commit on main (raw git -> no authorship note).
    std::fs::write(repo.path().join("base.txt"), "base content\n").unwrap();
    repo.git_og(&["add", "-A"]).unwrap();
    repo.git_og(&["commit", "-m", "B0 initial"]).unwrap();
    repo.git_og(&["branch", "-M", "main"]).unwrap();
    let b0_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    // B1, B2, B3: teammate commits on main, no notes.
    for i in 1..=3 {
        std::fs::write(
            repo.path().join(format!("teammate{i}.txt")),
            format!("teammate change {i}\n"),
        )
        .unwrap();
        repo.git_og(&["add", "-A"]).unwrap();
        repo.git_og(&["commit", "-m", &format!("B{i} teammate change")])
            .unwrap();
    }
    let b2_sha = repo
        .git_og(&["rev-parse", "HEAD~1"])
        .unwrap()
        .trim()
        .to_string();
    let b3_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    // feature branch off B0 with 3 AI commits (each gets a note via the wrapper).
    repo.git_og(&["checkout", "-b", "feature", &b0_sha])
        .unwrap();
    let mut feat = repo.filename("feature.txt");
    feat.set_contents(crate::lines!["// P1 ai line".ai()]);
    repo.stage_all_and_commit("P1").unwrap();
    feat.insert_at(1, crate::lines!["// P2 ai line".ai()]);
    repo.stage_all_and_commit("P2").unwrap();
    feat.insert_at(2, crate::lines!["// P3 ai line".ai()]);
    let head_sha = repo.stage_all_and_commit("P3").unwrap().commit_sha;

    // Squash merge: one new commit S on top of B3 (raw git).
    repo.git_og(&["checkout", "main"]).unwrap();
    std::fs::write(
        repo.path().join("feature.txt"),
        "// P1 ai line\n// P2 ai line\n// P3 ai line\n",
    )
    .unwrap();
    repo.git_og(&["add", "-A"]).unwrap();
    repo.git_og(&["commit", "-m", "Squash merge feature (#PR)"])
        .unwrap();
    let squash_sha = repo
        .git_og(&["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_string();

    let git_ai_repo = GitAiRepository::find_repository_in_path(repo.path().to_str().unwrap())
        .expect("Failed to find repository");
    let event = CiEvent::Merge {
        merge_commit_sha: squash_sha.clone(),
        head_ref: "feature".to_string(),
        head_sha: head_sha.clone(),
        base_ref: "main".to_string(),
        base_sha: b3_sha.clone(),
        fork_clone_url: None,
    };
    let ctx = CiContext::with_repository(git_ai_repo, event);
    ctx.run_with_options(CiRunOptions {
        skip_fetch_notes: true,
        skip_fetch_base: true,
        skip_fetch_fork_notes: true,
        skip_fetch_sync_refs: false,
        skip_push: true,
    })
    .expect("CI merge rewrite should succeed");

    // S should be attributed; unrelated base commits B2/B3 must not be polluted.
    assert!(
        repo.read_authorship_note(&squash_sha).is_some(),
        "squash commit S ({squash_sha}) should receive the rewritten authorship note"
    );
    assert!(
        repo.read_authorship_note(&b2_sha).is_none(),
        "#1473 regression: unrelated base commit B2 ({b2_sha}) must not receive a note"
    );
    assert!(
        repo.read_authorship_note(&b3_sha).is_none(),
        "#1473 regression: unrelated base commit B3 ({b3_sha}) must not receive a note"
    );
}

crate::reuse_tests_in_worktree!(
    test_ci_squash_merge_basic,
    test_ci_squash_merge_multiple_files,
    test_ci_squash_merge_mixed_ai_and_human_content,
    test_ci_squash_merge_no_notes_no_authorship_created,
    test_ci_rebase_merge_commit_order_pairing,
    test_ci_local_sync_skips_when_current_rebased_commit_already_has_note,
    test_ci_local_sync_skips_non_rebase_force_push,
    test_ci_local_open_pr_rebase_single_commit,
    test_ci_local_open_pr_rebase_two_commits,
    test_ci_local_merge_squash_on_linear_main_does_not_note_base_commits,
    test_ci_local_rebase_merge_with_abbreviated_merge_sha,
    test_ci_local_rebase_merge_two_commits,
    test_ci_local_rebase_merge_three_commits,
    test_ci_squash_merge_mixed_content,
    test_ci_squash_merge_empty_notes_preserved,
    test_ci_squash_merge_with_manual_changes,
    test_ci_rebase_merge_multiple_commits,
    test_ci_squash_merge_basic_standard_human,
    test_ci_squash_merge_mixed_content_standard_human,
    test_ci_squash_merge_with_manual_changes_standard_human,
    test_ci_rebase_merge_multiple_commits_standard_human,
    test_ci_squash_merge_not_misclassified_as_rebase_on_linear_main,
);
