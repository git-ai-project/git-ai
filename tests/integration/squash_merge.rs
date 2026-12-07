use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use git_ai::authorship::authorship_log_serialization::AuthorshipLog;
use std::collections::HashMap;

fn deterministic_commit_env(timestamp: &'static str) -> [(&'static str, &'static str); 2] {
    [
        ("GIT_AUTHOR_DATE", timestamp),
        ("GIT_COMMITTER_DATE", timestamp),
    ]
}

/// Test merge --squash with a simple feature branch containing AI and human edits
#[test]
fn test_prepare_working_log_simple_squash() {
    let repo = TestRepo::new();
    let mut file = repo.filename("main.txt");

    // Create master branch with initial content
    file.set_contents(crate::lines!["line 1", "line 2", "line 3", ""]);
    repo.stage_all_and_commit("Initial commit on master")
        .unwrap();

    let default_branch = repo.current_branch();

    // Create feature branch
    repo.git(&["checkout", "-b", "feature"]).unwrap();

    // Add AI changes on feature branch
    file.insert_at(3, crate::lines!["// AI added feature".ai()]);
    repo.stage_all_and_commit_with_env(
        "Add AI feature",
        &deterministic_commit_env("2030-01-01T00:00:00Z"),
    )
    .unwrap();

    // Add human changes on feature branch
    file.insert_at(4, crate::lines!["// Human refinement"]);
    repo.stage_all_and_commit_with_env(
        "Human refinement",
        &deterministic_commit_env("2030-01-01T00:00:01Z"),
    )
    .unwrap();

    // Go back to master and squash merge
    repo.git(&["checkout", &default_branch]).unwrap();
    repo.git(&["merge", "--squash", "feature"]).unwrap();
    repo.commit("Squashed feature").unwrap();

    // Verify AI attribution is preserved
    file.assert_lines_and_blame(crate::lines![
        "line 1".human(),
        "line 2".human(),
        "line 3".human(),
        "// AI added feature".ai(),
        "// Human refinement".human()
    ]);

    // Verify stats for squashed commit
    let stats = repo.stats().unwrap();
    assert_eq!(stats.git_diff_added_lines, 2, "Squash commit adds 2 lines");
    assert_eq!(stats.ai_additions, 1, "1 AI line from feature branch");
    assert_eq!(stats.ai_accepted, 1, "1 AI line accepted without edits");
    assert_eq!(
        stats.human_additions, 1,
        "1 human lines from feature branch"
    );
}

/// Test merge --squash with out-of-band changes on master (handles 3-way merge)
#[test]
fn test_prepare_working_log_squash_with_main_changes() {
    let repo = TestRepo::new();
    let mut file = repo.filename("document.txt");

    // Create master branch with initial content
    file.set_contents(crate::lines!["section 1", "section 2", "section 3"]);
    repo.stage_all_and_commit("Initial commit").unwrap();

    let default_branch = repo.current_branch();

    // Create feature branch and add AI changes
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.insert_at(3, crate::lines!["// AI feature addition at end".ai()]);
    repo.stage_all_and_commit("AI adds feature").unwrap();

    // Switch back to master and make out-of-band changes
    repo.git(&["checkout", &default_branch]).unwrap();

    // Re-initialize file after checkout to get current master state
    let mut file = repo.filename("document.txt");
    file.insert_at(0, crate::lines!["// Master update at top"]);
    repo.stage_all_and_commit("Out-of-band update on master")
        .unwrap();

    // Squash merge feature into master
    repo.git(&["merge", "--squash", "feature"]).unwrap();
    repo.stage_all_and_commit("Squashed feature with out-of-band")
        .unwrap();

    // Verify both changes are present with correct attribution.
    // "section 3" gets AI attribution because git's diff includes it in the hunk
    // (its trailing newline changed when the AI line was appended after it).
    file.assert_lines_and_blame(crate::lines![
        "// Master update at top".human(),
        "section 1".human(),
        "section 2".human(),
        "section 3".ai(),
        "// AI feature addition at end".ai()
    ]);

    // Verify stats for squashed commit
    let stats = repo.stats().unwrap();
    assert_eq!(
        stats.git_diff_added_lines, 2,
        "Squash commit adds 2 lines from feature (includes newline)"
    );
    assert_eq!(stats.ai_additions, 2, "2 AI lines from feature branch");
    assert_eq!(stats.ai_accepted, 2, "2 AI lines accepted without edits");
    assert_eq!(
        stats.human_additions, 0,
        "0 human lines from feature branch"
    );
}

/// Test merge --squash with multiple AI sessions and human edits
#[test]
fn test_prepare_working_log_squash_multiple_sessions() {
    let repo = TestRepo::new();
    let mut file = repo.filename("file.txt");

    // Create master branch
    file.set_contents(crate::lines!["header", "body", "footer"]);
    repo.stage_all_and_commit("Initial").unwrap();

    let default_branch = repo.current_branch();

    // Create feature branch
    repo.git(&["checkout", "-b", "feature"]).unwrap();

    // First AI session
    file.insert_at(1, crate::lines!["// AI session 1".ai()]);
    repo.stage_all_and_commit("AI session 1").unwrap();

    // Human edit
    file.insert_at(3, crate::lines!["// Human addition"]);
    repo.stage_all_and_commit("Human edit").unwrap();

    // Second AI session (different agent - simulated by new checkpoint)
    file.insert_at(5, crate::lines!["// AI session 2".ai()]);
    repo.stage_all_and_commit("AI session 2").unwrap();

    // Squash merge into master
    repo.git(&["checkout", &default_branch]).unwrap();
    repo.git(&["merge", "--squash", "feature"]).unwrap();
    repo.commit("Squashed multiple sessions").unwrap();

    // Verify all authorship is preserved.
    // "footer" gets AI attribution because git's diff includes it in the hunk
    // (trailing newline changed when AI session 2 appended after it).
    file.assert_lines_and_blame(crate::lines![
        "header".human(),
        "// AI session 1".ai(),
        "body".human(),
        "// Human addition".human(),
        "footer".ai(),
        "// AI session 2".ai()
    ]);

    // Verify stats for squashed commit with multiple sessions
    let stats = repo.stats().unwrap();
    assert_eq!(
        stats.git_diff_added_lines, 4,
        "Squash commit adds 4 lines total (includes newline)"
    );
    assert_eq!(
        stats.ai_additions, 3,
        "3 AI lines from feature branch (both sessions + trailing-newline on footer)"
    );
    assert_eq!(stats.ai_accepted, 3, "3 AI lines accepted without edits");
    assert_eq!(
        stats.human_additions, 1,
        "1 human line from feature branch (Human addition)"
    );
}

/// Test merge --squash with mixed additions (AI code edited by human before commit)
#[test]
fn test_prepare_working_log_squash_with_mixed_additions() {
    let repo = TestRepo::new();
    let mut file = repo.filename("code.txt");

    // Create master branch with initial content
    file.set_contents(crate::lines![
        "function start() {",
        "  // initial code",
        "}"
    ]);
    repo.stage_all_and_commit("Initial commit").unwrap();

    let default_branch = repo.current_branch();

    // Create feature branch
    repo.git(&["checkout", "-b", "feature"]).unwrap();

    // AI adds 3 lines (without committing)
    file.insert_at(
        2,
        crate::lines![
            "  const x = 1;".ai(),
            "  const y = 2;".ai(),
            "  const z = 3;".ai()
        ],
    );

    // Human immediately edits the middle AI line (before committing)
    // This creates a "mixed addition" - AI generated, human edited
    file.replace_at(3, "  const y = 20; // human modified");

    // Now commit with both AI and human changes together
    repo.stage_all_and_commit("AI adds variables, human refines")
        .unwrap();

    file.insert_at(
        0,
        crate::lines![
            "// AI comment".ai(),
            "// Describing the code".ai(),
            "// And how it works".ai(),
        ],
    );

    repo.stage_all_and_commit("AI adds comment").unwrap();

    // Squash merge back to master
    repo.git(&["checkout", &default_branch]).unwrap();
    repo.git(&["merge", "--squash", "feature"]).unwrap();
    let squash_commit = repo.commit("Squashed feature with mixed edits").unwrap();
    squash_commit.print_authorship();

    // Verify attribution - edited line should be human
    file.assert_lines_and_blame(crate::lines![
        "// AI comment".ai(),
        "// Describing the code".ai(),
        "// And how it works".ai(),
        "function start() {".human(),
        "  // initial code".human(),
        "  const x = 1;".ai(),
        "  const y = 20; // human modified".human(), // Human edited AI line
        "  const z = 3;".ai(),
        "}".human()
    ]);

    // Verify stats
    let stats = repo.stats().unwrap();
    println!("stats: {:?}", stats);
    assert_eq!(
        stats.git_diff_added_lines, 6,
        "Squash commit adds 6 lines total"
    );
    assert_eq!(stats.ai_additions, 5, "5 AI lines total");
    assert_eq!(stats.ai_accepted, 5, "5 AI lines accepted");
    assert_eq!(stats.human_additions, 1, "1 human addition");

    // Verify session records exist (sessions don't have stats fields)
    let sessions = &squash_commit.authorship_log.metadata.sessions;
    assert!(
        !sessions.is_empty(),
        "Should have at least one session record"
    );

    // Sessions don't track stats like prompts did - they only have agent_id, human_author, messages, etc.
    for (session_id, session_record) in sessions {
        println!(
            "Session {}: agent_id={:?}, human_author={:?}",
            session_id, session_record.agent_id, session_record.human_author
        );
    }
}

/// Test that custom attributes set via config are preserved through a squash merge
/// when the real post-commit pipeline injects them.
#[test]
fn test_squash_merge_preserves_custom_attributes_from_config() {
    let mut repo = TestRepo::new_dedicated_daemon();

    // Configure custom attributes via config patch
    let mut attrs = HashMap::new();
    attrs.insert("employee_id".to_string(), "E303".to_string());
    attrs.insert("team".to_string(), "data".to_string());
    repo.patch_git_ai_config(|patch| {
        patch.custom_attributes = Some(attrs.clone());
    });

    // Create initial commit on default branch
    let mut file = repo.filename("main.txt");
    file.set_contents(crate::lines!["line 1", "line 2", "line 3", ""]);
    repo.stage_all_and_commit("Initial commit").unwrap();
    let default_branch = repo.current_branch();

    // Create feature branch with AI commit
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.insert_at(3, crate::lines!["// AI feature line".ai()]);
    repo.stage_all_and_commit_with_env(
        "Add AI feature",
        &deterministic_commit_env("2030-01-02T00:00:00Z"),
    )
    .unwrap();

    // Add another AI commit on the feature branch
    file.insert_at(4, crate::lines!["// AI feature line 2".ai()]);
    repo.stage_all_and_commit_with_env(
        "Add AI feature 2",
        &deterministic_commit_env("2030-01-02T00:00:01Z"),
    )
    .unwrap();

    // Verify custom attributes were set on the feature commits
    let feature_sha = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_string();
    let feature_note = repo
        .read_authorship_note(&feature_sha)
        .expect("feature commit should have authorship note");
    let feature_log =
        AuthorshipLog::deserialize_from_string(&feature_note).expect("parse feature note");
    for prompt in feature_log.metadata.sessions.values() {
        assert_eq!(
            prompt.custom_attributes.as_ref(),
            Some(&attrs),
            "precondition: feature commit should have custom_attributes from config"
        );
    }

    // Go back to default branch and squash merge
    repo.git(&["checkout", &default_branch]).unwrap();
    repo.git(&["merge", "--squash", "feature"]).unwrap();
    repo.commit("Squashed feature").unwrap();

    // Verify custom attributes survived the squash merge
    let squash_sha = repo.git(&["rev-parse", "HEAD"]).unwrap().trim().to_string();
    let squash_note = repo
        .read_authorship_note(&squash_sha)
        .expect("squash commit should have authorship note");
    let squash_log =
        AuthorshipLog::deserialize_from_string(&squash_note).expect("parse squash note");
    assert!(
        !squash_log.metadata.sessions.is_empty(),
        "squash commit should have session records"
    );
    for prompt in squash_log.metadata.sessions.values() {
        assert_eq!(
            prompt.custom_attributes.as_ref(),
            Some(&attrs),
            "custom_attributes should be preserved through squash merge"
        );
    }

    // Also verify the AI attribution itself survived
    file.assert_lines_and_blame(crate::lines![
        "line 1".human(),
        "line 2".human(),
        "line 3".human(),
        "// AI feature line".ai(),
        "// AI feature line 2".ai()
    ]);
}

/// Regression test for #950: squash rebase should preserve all AI attribution
/// even when two sessions have interleaved lines
#[test]
fn test_squash_rebase_preserves_interleaved_attribution() {
    let repo = TestRepo::new();

    // Create initial commit
    let mut file = repo.filename("module.py");
    file.set_contents(crate::lines!["# module"]);
    repo.stage_all_and_commit("initial").unwrap();
    let main_branch = repo.current_branch();

    repo.git(&["checkout", "-b", "feature"]).unwrap();

    // Session A creates a 5-line class
    file.set_contents(crate::lines![
        "class Store:".ai(),
        "    def __init__(self):".ai(),
        "        self.data = {}".ai(),
        "    def get(self, k):".ai(),
        "        return self.data.get(k)".ai(),
    ]);
    repo.stage_all_and_commit("Session A: create Store class")
        .unwrap();

    // Session B adds interleaved lines (some between A's lines, some after)
    file.set_contents(crate::lines![
        "class Store:".ai(),
        "    \"\"\"A data store.\"\"\"".ai(),
        "    def __init__(self):".ai(),
        "        self.data = {}".ai(),
        "        self.cache = {}".ai(),
        "    def get(self, k):".ai(),
        "        \"\"\"Get value.\"\"\"".ai(),
        "        return self.data.get(k)".ai(),
        "    def set(self, k, v):".ai(),
        "        self.data[k] = v".ai(),
    ]);
    repo.stage_all_and_commit("Session B: add docstrings and set method")
        .unwrap();

    // Squash the two commits using merge --squash
    repo.git(&["checkout", &main_branch]).unwrap();
    repo.git(&["merge", "--squash", "feature"]).unwrap();
    repo.stage_all_and_commit("squash merge").unwrap();

    let stats = repo.stats().unwrap();

    assert_eq!(
        stats.ai_additions, 10,
        "All 10 lines should be AI-attributed after squash, got ai={} human={}",
        stats.ai_additions, stats.human_additions
    );
    assert_eq!(stats.human_additions, 0, "No human lines expected");

    // Verify each line individually via blame — the stats check above could in theory
    // pass if the numbers happen to match but the wrong lines are attributed.
    file.assert_lines_and_blame(crate::lines![
        "class Store:".ai(),
        "    \"\"\"A data store.\"\"\"".ai(),
        "    def __init__(self):".ai(),
        "        self.data = {}".ai(),
        "        self.cache = {}".ai(),
        "    def get(self, k):".ai(),
        "        \"\"\"Get value.\"\"\"".ai(),
        "        return self.data.get(k)".ai(),
        "    def set(self, k, v):".ai(),
        "        self.data[k] = v".ai(),
    ]);
}

/// Variant of test_prepare_working_log_squash_with_main_changes using unattributed (legacy)
/// human checkpoints. With git diff-tree hunk-shift, "section 3" gains AI attribution
/// because git's diff includes it in the hunk (trailing newline changed when AI appended
/// a line after it). This matches git's own attribution semantics.
#[test]
fn test_prepare_working_log_squash_with_main_changes_standard_human() {
    let repo = TestRepo::new_with_daemon_scope(crate::repos::test_repo::DaemonTestScope::Dedicated);
    let mut file = repo.filename("document.txt");

    // Create master branch with initial content
    file.set_contents(crate::lines![
        "section 1".unattributed_human(),
        "section 2".unattributed_human(),
        "section 3".unattributed_human()
    ]);
    repo.stage_all_and_commit("Initial commit").unwrap();

    let default_branch = repo.current_branch();

    // Create feature branch and add AI changes
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    file.insert_at(3, crate::lines!["// AI feature addition at end".ai()]);
    repo.stage_all_and_commit("AI adds feature").unwrap();

    // Switch back to master and make out-of-band changes
    repo.git(&["checkout", &default_branch]).unwrap();

    // Re-initialize file after checkout to get current master state
    let mut file = repo.filename("document.txt");
    file.insert_at(
        0,
        crate::lines!["// Master update at top".unattributed_human()],
    );
    repo.stage_all_and_commit("Out-of-band update on master")
        .unwrap();

    // Squash merge feature into master
    repo.git(&["merge", "--squash", "feature"]).unwrap();
    repo.stage_all_and_commit("Squashed feature with out-of-band")
        .unwrap();

    // "section 3" gets AI attribution because git's diff includes it in the hunk
    // (trailing newline changed when AI appended a line after it).
    file.assert_lines_and_blame(crate::lines![
        "// Master update at top".human(),
        "section 1".human(),
        "section 2".human(),
        "section 3".ai(),
        "// AI feature addition at end".ai()
    ]);

    let stats = repo.stats().unwrap();
    assert_eq!(
        stats.git_diff_added_lines, 2,
        "Squash commit adds 2 lines from feature (includes newline)"
    );
    assert_eq!(stats.ai_additions, 2, "2 AI lines from feature branch");
    assert_eq!(stats.ai_accepted, 2, "2 AI lines accepted without edits");
    assert_eq!(
        stats.human_additions, 0,
        "0 human lines from feature branch"
    );
}

/// Variant of test_prepare_working_log_squash_multiple_sessions using unattributed (legacy)
/// human checkpoints. With git diff-tree hunk-shift, "footer" gains AI attribution because
/// git's diff includes it in the hunk (trailing newline changed when AI session 2 appended).
#[test]
fn test_prepare_working_log_squash_multiple_sessions_standard_human() {
    let repo = TestRepo::new();
    let mut file = repo.filename("file.txt");

    // Create master branch
    file.set_contents(crate::lines![
        "header".unattributed_human(),
        "body".unattributed_human(),
        "footer".unattributed_human()
    ]);
    repo.stage_all_and_commit("Initial").unwrap();

    let default_branch = repo.current_branch();

    // Create feature branch
    repo.git(&["checkout", "-b", "feature"]).unwrap();

    // First AI session
    file.insert_at(1, crate::lines!["// AI session 1".ai()]);
    repo.stage_all_and_commit("AI session 1").unwrap();

    // Human edit
    file.insert_at(3, crate::lines!["// Human addition".unattributed_human()]);
    repo.stage_all_and_commit("Human edit").unwrap();

    // Second AI session (different agent - simulated by new checkpoint)
    file.insert_at(5, crate::lines!["// AI session 2".ai()]);
    repo.stage_all_and_commit("AI session 2").unwrap();

    // Squash merge into master
    repo.git(&["checkout", &default_branch]).unwrap();
    repo.git(&["merge", "--squash", "feature"]).unwrap();
    repo.commit("Squashed multiple sessions").unwrap();

    // "footer" gets AI attribution — git's diff includes it in the hunk
    // (trailing newline changed when AI session 2 appended after it).
    file.assert_lines_and_blame(crate::lines![
        "header".human(),
        "// AI session 1".ai(),
        "body".human(),
        "// Human addition".human(),
        "footer".ai(),
        "// AI session 2".ai()
    ]);

    let stats = repo.stats().unwrap();
    assert_eq!(
        stats.git_diff_added_lines, 4,
        "Squash commit adds 4 lines total (includes newline)"
    );
    assert_eq!(
        stats.ai_additions, 3,
        "3 AI lines from feature branch (both sessions + trailing-newline on footer)"
    );
    assert_eq!(stats.ai_accepted, 3, "3 AI lines accepted without edits");
    assert_eq!(
        stats.human_additions, 1,
        "1 recovered KnownHuman-attested line"
    );
    assert_eq!(stats.unknown_additions, 0, "no unattested lines remain");
}

crate::reuse_tests_in_worktree!(
    test_prepare_working_log_simple_squash,
    test_prepare_working_log_squash_with_main_changes,
    test_prepare_working_log_squash_multiple_sessions,
    test_prepare_working_log_squash_with_mixed_additions,
    test_prepare_working_log_squash_with_main_changes_standard_human,
    test_prepare_working_log_squash_multiple_sessions_standard_human,
);

fn squash_args<'a>(squash: &'a str, head: &'a str, onto: &'a str) -> [&'a str; 15] {
    [
        "ci",
        "local",
        "merge",
        "--merge-commit-sha",
        squash.trim(),
        "--base-ref",
        "main",
        "--head-ref",
        "feature",
        "--head-sha",
        head.trim(),
        "--base-sha",
        onto,
        "--skip-fetch",
        "--skip-push",
    ]
}

#[rstest::rstest]
#[case::default(&[], 1)]
#[case::icase(&[("GIT_ICASE_PATHSPECS", "1")], 1)]
#[case::many_icase(&[("GIT_ICASE_PATHSPECS", "1")], 9)]
#[case::glob(&[("GIT_GLOB_PATHSPECS", "1")], 9)]
#[case::literal(&[("GIT_LITERAL_PATHSPECS", "1")], 1)]
#[case::noglob(&[("GIT_NOGLOB_PATHSPECS", "1")], 9)]
fn squash_does_not_credit_incoming_lookalike_as_a_rename(
    #[case] env: &[(&str, &str)],
    #[case] copies: usize,
) {
    let repo = TestRepo::new();
    let (middle, destination) = if env.is_empty() {
        ("stage β", "final [α]")
    } else {
        ("renamed", "final [name]")
    };
    repo.filename("base").set_contents(crate::lines!["base"]);
    repo.stage_all_and_commit("base").unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    repo.filename("deleted")
        .set_contents(crate::lines!["@AGENTS.md".ai()]);
    repo.filename("old")
        .set_contents(crate::lines!["code".ai()]);
    let others: Vec<_> = (0..copies).map(|i| format!("Second{i}")).collect();
    for name in &others {
        repo.filename(&format!("old{name}"))
            .set_contents(crate::lines!["second file".ai()]);
    }
    let first = repo.stage_all_and_commit("feature").unwrap();
    assert_eq!(first.authorship_log.metadata.sessions.len(), 2 + copies);
    let first = first.commit_sha;
    repo.git_og(&["rm", "deleted"]).unwrap();
    for name in &others {
        repo.git_og(&["mv", &format!("old{name}"), name]).unwrap();
    }
    repo.git_og(&["mv", "old", middle]).unwrap();
    repo.git_og(&["commit", "-m", "delete and rename"]).unwrap();

    repo.git_og(&["checkout", "main"]).unwrap();
    repo.filename("incoming")
        .set_contents(crate::lines!["@AGENTS.md"]);
    // This parent-only credit must not be replayed with the source notes.
    repo.filename("main-only")
        .set_contents(crate::lines!["parent credit".ai()]);
    let onto = repo
        .stage_all_and_commit("unrelated files")
        .unwrap()
        .commit_sha;
    repo.git_og(&["checkout", "feature"]).unwrap();
    repo.git_og(&["merge", "--no-edit", "main"]).unwrap();
    let head = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let diff = repo
        .git_og(&["diff", "-M", "--name-status", &first, head.trim()])
        .unwrap();
    assert!(diff.contains("R100\tdeleted\tincoming"), "{diff}");

    repo.git_og(&["checkout", "main"]).unwrap();
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    repo.git_og(&["mv", middle, destination]).unwrap();
    if env.is_empty() {
        // A mode-only change did not introduce the incoming line either.
        repo.git_og(&["update-index", "--chmod=+x", "incoming"])
            .unwrap();
    }
    repo.git_og(&["commit", "-m", "squash"]).unwrap();
    let squash = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let args = squash_args(&squash, &head, &onto);
    let note = if env.is_empty() {
        use git_ai::authorship::rewrite::{RewriteEvent, handle_rewrite_event};
        use git_ai::git::repository::find_repository_in_path;

        // Reject revision options without requiring --end-of-options (Git 2.24+).
        let git_repo = find_repository_in_path(repo.path().to_str().unwrap()).unwrap();
        let invalid = RewriteEvent::SquashMerge {
            source_head: head.trim().into(),
            squash_commit: "--all".into(),
            onto: onto.clone(),
        };
        let error = handle_rewrite_event(&git_repo, invalid).unwrap_err();
        assert!(error.to_string().contains("Invalid squash revision"));

        let trace = repo.test_home_path().join("git-commands.log");
        repo.git_ai_with_env(&args, &[("GIT_TRACE_PERFORMANCE", trace.to_str().unwrap())])
            .unwrap();
        let commands = std::fs::read_to_string(trace).unwrap();
        assert!(commands.contains(&format!("rev-list --parents -1 {} --", squash.trim())));
        assert!(commands.contains(&format!("--diff-filter=d -r -z {} --", squash.trim())));
        repo.read_authorship_note(squash.trim()).unwrap()
    } else {
        // Use cached notes: Git's ls-tree cannot handle inherited icase/glob.
        let path = repo.test_home_path().join("notes.db");
        let mut db = git_ai::notes::db::NotesDatabase::open_at_path(&path).unwrap();
        let source = repo.read_authorship_note(&first).unwrap();
        db.cache_synced_notes(&[(first, source)]).unwrap();
        let mut env = env.to_vec();
        env.push(("GIT_AI_NOTES_BACKEND_KIND", "http"));
        env.push(("GIT_AI_NOTES_BACKEND_URL", "http://127.0.0.1:1"));
        env.push(("GIT_AI_TEST_NOTES_DB_PATH", path.to_str().unwrap()));
        repo.git_ai_with_env(&args, &env).unwrap();
        let note = db.get_note(squash.trim()).unwrap().unwrap();
        repo.git_og(&["notes", "--ref=ai", "add", "-m", &note, squash.trim()])
            .unwrap();
        note
    };
    let log = AuthorshipLog::deserialize_from_string(&note).unwrap();
    let mut files: Vec<_> = log
        .attestations
        .iter()
        .map(|a| a.file_path.as_str())
        .collect();
    files.sort_unstable();
    let mut expected: Vec<_> = others.iter().map(String::as_str).collect();
    expected.push(destination);
    assert_eq!(files, expected);
    assert_eq!(log.metadata.sessions.len(), 1 + copies);
    repo.filename(destination)
        .assert_lines_and_blame(crate::lines!["code".ai()]);
    for name in &others {
        repo.filename(name)
            .assert_lines_and_blame(crate::lines!["second file".ai()]);
    }
    assert_eq!(repo.stats().unwrap().ai_additions as usize, 1 + copies);
}

#[rstest::rstest]
#[case::present(None, None)]
#[case::missing_commit(Some("HEAD"), None)]
#[case::missing_tree(Some("HEAD^{tree}"), None)]
#[case::ci_retry(Some("HEAD^{tree}"), Some("new"))]
#[case::ci_no_remap(Some("HEAD^{tree}"), Some("old"))]
#[case::ci_no_surviving_remap(Some("HEAD^{tree}"), Some("removed"))]
fn squash_rename_at_shallow_boundary(#[case] missing: Option<&str>, #[case] ci: Option<&str>) {
    use git_ai::authorship::rewrite::{RewriteEvent, handle_rewrite_event};
    use git_ai::git::repository::find_repository_in_path;

    let repo = TestRepo::new();
    repo.git_og(&["commit", "--allow-empty", "-m", "base"])
        .unwrap();
    repo.git_og(&["branch", "-M", "main"]).unwrap();
    let stale = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    repo.filename("old")
        .set_contents(crate::lines!["code".ai()]);
    repo.filename("deleted")
        .set_contents(crate::lines!["@AGENTS.md".ai()]);
    repo.filename("other")
        .set_contents(crate::lines!["keep".ai()]);
    let mut head = repo.stage_all_and_commit("feature").unwrap().commit_sha;

    let destination = ci.unwrap_or("new");
    let rename = destination == "new";
    if destination == "removed" {
        repo.git_og(&["mv", "old", destination]).unwrap();
        repo.git_og(&["commit", "-m", "intermediate rename"])
            .unwrap();
        head = repo.git_og(&["rev-parse", "HEAD"]).unwrap().trim().into();
    }
    let incoming = if rename {
        std::fs::read(repo.path().join("deleted")).unwrap()
    } else {
        b"unrelated\n".to_vec()
    };
    repo.git_og(&["checkout", "main"]).unwrap();
    std::fs::write(repo.path().join("incoming"), incoming).unwrap();
    repo.git_og(&["add", "incoming"]).unwrap();
    repo.git_og(&["commit", "-m", "advance main"]).unwrap();
    let missing_oid = missing.map(|rev| repo.git_og(&["rev-parse", rev]).unwrap());
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    repo.git_og(&["rm", "-f", "deleted"]).unwrap();
    if rename {
        repo.git_og(&["mv", "old", destination]).unwrap();
    } else if destination == "removed" {
        repo.git_og(&["rm", "-f", destination]).unwrap();
    }
    repo.git_og(&["commit", "-m", "squash"]).unwrap();
    let squash = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let diff = repo
        .git_og(&["diff", "-M", "--name-status", &head, squash.trim()])
        .unwrap();
    assert_eq!(diff.contains("R100\tdeleted\tincoming"), rename, "{diff}");
    let git_repo = find_repository_in_path(repo.path().to_str().unwrap()).unwrap();
    let dir = git_repo.common_dir();
    std::fs::write(dir.join("shallow"), &squash).unwrap();
    std::fs::write(dir.join("shallow.lock"), "busy").unwrap();
    let hidden = missing_oid.map(|oid| {
        let (bucket, object) = oid.trim().split_at(2);
        let path = dir.join("objects").join(bucket).join(object);
        std::fs::rename(&path, path.with_extension("unavailable")).unwrap();
        path
    });
    if ci.is_some() {
        let args = squash_args(&squash, &head, stale.trim());
        if rename {
            let failed = repo
                .git_ai_command_without_pre_sync_for_test(&args, &[])
                .output()
                .unwrap();
            assert!(!failed.status.success());
            assert!(String::from_utf8_lossy(&failed.stderr).contains("fetch the landing parent"));
            assert!(repo.read_authorship_note(squash.trim()).is_none());
            let path = hidden.unwrap();
            std::fs::rename(path.with_extension("unavailable"), &path).unwrap();
        }
        // No remap: CI must also succeed without the parent tree.
        repo.git_ai(&args).unwrap();
    } else {
        handle_rewrite_event(
            &git_repo,
            RewriteEvent::SquashMerge {
                source_head: head,
                squash_commit: squash.trim().into(),
                onto: stale.trim().into(),
            },
        )
        .unwrap();
    }

    let note = repo.read_authorship_note(squash.trim()).unwrap();
    let log = AuthorshipLog::deserialize_from_string(&note).unwrap();
    let credits = |path: &str| log.attestations.iter().any(|a| a.file_path == path);
    assert!(credits("other"));
    assert!(!credits("incoming"));
    let keep_destination = destination != "removed" && (missing.is_none() || ci.is_some());
    assert_eq!(credits(destination), keep_destination);
    assert_eq!(log.attestations.len(), 1 + usize::from(keep_destination));
    assert_eq!(log.metadata.sessions.len(), log.attestations.len());
    let marker = std::fs::read_to_string(dir.join("shallow")).unwrap();
    assert_eq!(marker, squash);
    assert_eq!(std::fs::read(dir.join("shallow.lock")).unwrap(), b"busy");
}

#[rstest::rstest]
#[case::edited_on_rename(false, false, true)]
#[case::edited_at_squash(true, false, true)]
#[case::local_rename(false, false, false)]
#[case::local_squash(true, false, false)]
#[case::one_renamed_line_survives(true, true, true)]
fn squash_checks_only_live_rename_credit(
    #[case] later: bool,
    #[case] keep_one: bool,
    #[case] ci: bool,
) {
    use git_ai::authorship::authorship_log::LineRange;
    use git_ai::authorship::rewrite::{RewriteEvent, handle_rewrite_event};
    use git_ai::git::repository::find_repository_in_path;

    let repo = TestRepo::new();
    let anchor = "enough unchanged content for Git to detect an edited rename\n";
    std::fs::write(repo.path().join("old"), anchor).unwrap();
    repo.git_og(&["add", "old"]).unwrap();
    repo.git_og(&["commit", "-m", "base"]).unwrap();
    repo.git_og(&["branch", "-M", "main"]).unwrap();
    let base = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    repo.git_og(&["checkout", "-b", "feature"]).unwrap();
    std::fs::write(repo.path().join("old"), format!("first\nsecond\n{anchor}")).unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "old"]).unwrap();
    let mut log = repo.stage_all_and_commit("credit").unwrap().authorship_log;
    repo.git_og(&["mv", "old", "new"]).unwrap();
    let file = repo.path().join("new");
    let original = if later { "first\nsecond\n" } else { "" };
    std::fs::write(&file, format!("{original}independent\n{anchor}")).unwrap();
    repo.git_og(&["commit", "-am", "rename and add"]).unwrap();
    let head = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let diff = repo
        .git_og(&["diff", "-M", "--name-status", "HEAD^", "HEAD"])
        .unwrap();
    assert!(diff.contains("\told\tnew"), "{diff}");
    // The new line shares the original turn, but was credited directly at "new".
    log.metadata.base_commit_sha = head.trim().into();
    log.attestations[0].file_path = "new".into();
    log.attestations[0].entries[0].line_ranges = vec![LineRange::Single(if later { 3 } else { 1 })];
    let note = log.serialize_to_string().unwrap();
    repo.git_og(&["notes", "--ref=ai", "add", "-m", &note, "HEAD"])
        .unwrap();
    repo.git_og(&["checkout", "main"]).unwrap();
    std::fs::write(repo.path().join("upstream"), "unrelated").unwrap();
    repo.git_og(&["add", "upstream"]).unwrap();
    repo.git_og(&["commit", "-m", "advance main"]).unwrap();
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    let kept = if keep_one { "second\n" } else { "" };
    std::fs::write(&file, format!("{kept}independent\n{anchor}")).unwrap();
    repo.git_og(&["commit", "-am", "squash"]).unwrap();
    let squash = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let tree = repo.git_og(&["rev-parse", "HEAD^^{tree}"]).unwrap();
    let git_repo = find_repository_in_path(repo.path().to_str().unwrap()).unwrap();
    let (bucket, object) = tree.trim().split_at(2);
    let dir = git_repo.common_dir();
    std::fs::write(dir.join("shallow"), &squash).unwrap();
    let path = dir.join("objects").join(bucket).join(object);
    std::fs::rename(&path, path.with_extension("held")).unwrap();
    if ci {
        let args = squash_args(&squash, &head, base.trim());
        if keep_one {
            let error = repo.git_ai(&args).unwrap_err();
            assert!(error.contains("fetch the landing parent"), "{error}");
            assert!(repo.read_authorship_note(squash.trim()).is_none());
            std::fs::rename(path.with_extension("held"), &path).unwrap();
        }
        repo.git_ai(&args).unwrap();
    } else {
        handle_rewrite_event(
            &git_repo,
            RewriteEvent::SquashMerge {
                source_head: head.trim().into(),
                squash_commit: squash.trim().into(),
                onto: base.trim().into(),
            },
        )
        .unwrap();
    }
    let note = repo.read_authorship_note(squash.trim()).unwrap();
    let result = AuthorshipLog::deserialize_from_string(&note).unwrap();
    assert_eq!(result.metadata.sessions, log.metadata.sessions);
    let file = &result.attestations[0];
    assert_eq!(file.file_path, "new");
    let ranges = &file.entries[0].line_ranges;
    assert!(ranges.iter().any(|r| r.contains(1)));
    assert_eq!(ranges.iter().any(|r| r.contains(2)), keep_one);
}

#[rstest::rstest]
#[case::renamed("incoming", false)]
#[case::removed("unrelated", false)]
#[case::shared("incoming", true)]
fn squash_keeps_shared_session_only_if_a_line_survives(#[case] incoming: &str, #[case] keep: bool) {
    let repo = TestRepo::new();
    repo.git(&["commit", "--allow-empty", "-m", "base"])
        .unwrap();
    repo.git(&["branch", "-M", "main"]).unwrap();
    repo.git(&["checkout", "-b", "feature"]).unwrap();
    // Both paths belong to the same session.
    std::fs::write(repo.path().join("deleted"), "@AGENTS.md\n").unwrap();
    std::fs::write(repo.path().join("code.txt"), "suggestion\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "deleted", "code.txt"])
        .unwrap();
    let source = repo.stage_all_and_commit("feature").unwrap();
    assert_eq!(source.authorship_log.metadata.sessions.len(), 1);
    repo.filename("deleted")
        .assert_lines_and_blame(crate::lines!["@AGENTS.md".ai()]);
    repo.filename("code.txt")
        .assert_lines_and_blame(crate::lines!["suggestion".ai()]);

    repo.git_og(&["checkout", "main"]).unwrap();
    let contents = if incoming == "unrelated" {
        "different\n"
    } else {
        "@AGENTS.md\n"
    };
    std::fs::write(repo.path().join(incoming), contents).unwrap();
    let onto = repo.stage_all_and_commit("incoming file").unwrap();
    repo.git_og(&["merge", "--squash", "feature"]).unwrap();
    repo.git_og(&["rm", "-f", "deleted"]).unwrap();
    if !keep {
        std::fs::write(repo.path().join("code.txt"), "human resolution\n").unwrap();
    }
    repo.git_og(&["commit", "-am", "squash"]).unwrap();
    let squash = repo.git_og(&["rev-parse", "HEAD"]).unwrap();
    let diff = repo
        .git_og(&["diff", "-M", "--name-status", &source.commit_sha, "HEAD"])
        .unwrap();
    assert_eq!(
        diff.contains("R100\tdeleted\tincoming"),
        incoming == "incoming",
        "{diff}"
    );

    let result = repo
        .git_ai(&squash_args(&squash, &source.commit_sha, &onto.commit_sha))
        .unwrap();
    let note = repo.read_authorship_note(squash.trim()).unwrap();
    let log = AuthorshipLog::deserialize_from_string(&note).unwrap();
    if keep {
        assert_eq!(log.attestations.len(), 1, "{note}");
        assert_eq!(log.attestations[0].file_path, "code.txt");
        assert_eq!(
            log.metadata.sessions,
            source.authorship_log.metadata.sessions
        );
        repo.filename("code.txt")
            .assert_lines_and_blame(crate::lines!["suggestion".ai()]);
        return;
    }
    repo.filename("code.txt")
        .assert_lines_and_blame(crate::lines!["human resolution".unattributed_human()]);
    assert_eq!(repo.stats().unwrap().ai_additions, 0);
    assert!(log.attestations.is_empty(), "{note}");
    assert!(log.metadata.sessions.is_empty(), "{result}\n{note}");
    assert!(result.contains("no AI authorship to track"), "{result}");
}
