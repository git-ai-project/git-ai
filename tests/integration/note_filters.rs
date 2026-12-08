use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::{TestRepo, with_worktree_mode};

#[test]
fn commit_and_amend_recheck_the_allowlist_without_a_checkpoint() {
    let repo = TestRepo::new_dedicated_daemon();
    repo.git_ai(&[
        "config",
        "set",
        "allow_repositories",
        "https://e.invalid/work/*",
    ])
    .unwrap();
    std::fs::write(repo.path().join("file"), "plain\n").unwrap();
    repo.git(&["add", "file"]).unwrap();
    repo.git(&["commit", "-m", "no remote"]).unwrap();
    repo.sync_daemon();
    let mut file = repo.filename("file");
    file.assert_committed_lines(lines!["plain".unattributed_human()]);
    assert!(repo.read_authorship_note("HEAD").is_none());

    repo.git(&["remote", "add", "origin", "git@e.invalid:home/app.git"])
        .unwrap();
    for (owner, allowed) in [("work", false), ("home", true)] {
        let rule = format!("https://e.invalid/{owner}/*");
        repo.git_ai(&["config", "set", "allow_repositories", &rule])
            .unwrap();
        repo.git(&["commit", "--amend", "-m", owner]).unwrap();
        repo.sync_daemon();
        file.assert_committed_lines(lines!["plain".unattributed_human()]);
        assert_eq!(repo.read_authorship_note("HEAD").is_some(), allowed);
    }
}

#[test]
fn excluded_worktree_remote_blocks_new_notes_but_keeps_existing_attribution() {
    let repo = with_worktree_mode(TestRepo::new_dedicated_daemon);
    repo.git(&["remote", "add", "origin", "git@e.invalid:work/app.git"])
        .unwrap();
    let path = repo.path().join("file");
    std::fs::write(&path, "first\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "file"]).unwrap();
    let first = repo.stage_all_and_commit("no filters").unwrap().commit_sha;
    let mut file = repo.filename("file");
    file.assert_committed_lines(lines!["first".ai()]);
    let original = repo.read_authorship_note(&first).unwrap();

    repo.git_ai(&[
        "config",
        "set",
        "allow_repositories",
        "https://e.invalid/work/*",
    ])
    .unwrap();
    repo.git_ai(&[
        "config",
        "set",
        "exclude_repositories",
        "https://e.invalid/home/*",
    ])
    .unwrap();
    std::fs::write(&path, "first\nsecond\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "file"]).unwrap();
    repo.git(&["config", "extensions.worktreeConfig", "true"])
        .unwrap();
    repo.git(&[
        "config",
        "--worktree",
        "remote.mirror.url",
        "ssh://git@e.invalid:22/home/app.git",
    ])
    .unwrap();
    repo.git(&["add", "file"]).unwrap();
    repo.git(&["commit", "-m", "excluded since checkpoint"])
        .unwrap();
    repo.sync_daemon();
    assert!(repo.read_authorship_note("HEAD").is_none());
    file.assert_committed_lines(lines!["first".ai(), "second".unattributed_human()]);
    assert_eq!(repo.read_authorship_note(&first).unwrap(), original);
}

#[test]
fn local_note_filters_leave_the_http_backend_queue_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.db");
    let repo = TestRepo::new_with_daemon_env(&[
        (
            "GIT_AI_TEST_CONFIG_PATCH",
            r#"{"notes_backend":{"kind":"http"}}"#,
        ),
        ("GIT_AI_TEST_NOTES_DB_PATH", path.to_str().unwrap()),
    ]);
    repo.git_ai(&["config", "set", "allow_repositories", "work/*"])
        .unwrap();
    std::fs::write(repo.path().join("file"), "plain\n").unwrap();
    repo.git(&["add", "file"]).unwrap();
    for args in [
        &["commit", "-m", "first"][..],
        &["commit", "--amend", "-m", "second"][..],
    ] {
        repo.git(args).unwrap();
        repo.sync_daemon();
        repo.filename("file")
            .assert_committed_lines(lines!["plain".unattributed_human()]);
        let head = repo.git(&["rev-parse", "HEAD"]).unwrap();
        assert!(repo.read_authorship_note("HEAD").is_none());
        let db = git_ai::notes::db::NotesDatabase::open_at_path(&path).unwrap();
        assert!(db.get_note(head.trim()).unwrap().is_some());
    }
}
