//! A change that only adds or removes the final newline never transfers ownership of
//! that line (W43). Files are written directly: `TestFile` never writes a final newline.

use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use std::fs;

const FILE: &str = "notes.txt";

fn write_as(repo: &TestRepo, contents: &str, checkpoint: &str) {
    fs::write(repo.path().join(FILE), contents).unwrap();
    repo.git_ai(&["checkpoint", checkpoint, FILE]).unwrap();
}

#[test]
fn test_human_append_after_unterminated_ai_line_keeps_ai_owner() {
    let repo = TestRepo::new();
    write_as(&repo, "ai one\nai last", "mock_ai");
    write_as(&repo, "ai one\nai last\nhuman added\n", "mock_known_human");
    repo.stage_all_and_commit("AI then human").unwrap();

    repo.filename(FILE).assert_lines_and_blame(crate::lines![
        "ai one".ai(),
        "ai last".ai(),
        "human added".human(),
    ]);
    let stats = repo.stats().unwrap();
    assert_eq!(stats.ai_additions, 2);
    assert_eq!(stats.human_additions, 1);
    assert_eq!(stats.unknown_additions, 0);
}

#[test]
fn test_ai_append_after_unterminated_human_line_keeps_human_owner() {
    let repo = TestRepo::new();
    write_as(&repo, "human one\nhuman last", "mock_known_human");
    write_as(&repo, "human one\nhuman last\nai added\n", "mock_ai");
    repo.stage_all_and_commit("Human then AI").unwrap();

    repo.filename(FILE).assert_lines_and_blame(crate::lines![
        "human one".human(),
        "human last".human(),
        "ai added".ai(),
    ]);
    let stats = repo.stats().unwrap();
    assert_eq!(stats.ai_additions, 1);
    assert_eq!(stats.human_additions, 2);
    assert_eq!(stats.unknown_additions, 0);
}

#[test]
fn test_removing_final_newline_before_commit_keeps_owners() {
    for (author, remover) in [
        ("mock_ai", "mock_known_human"),
        ("mock_known_human", "mock_ai"),
    ] {
        let repo = TestRepo::new();
        write_as(&repo, "one\nlast\n", author);
        write_as(&repo, "one\nlast", remover);
        repo.stage_all_and_commit("Remove final newline").unwrap();

        let stats = repo.stats().unwrap();
        let (ai, human) = if author == "mock_ai" { (2, 0) } else { (0, 2) };
        assert_eq!(stats.ai_additions, ai, "{author} then {remover}");
        assert_eq!(stats.human_additions, human, "{author} then {remover}");
        assert_eq!(stats.unknown_additions, 0, "{author} then {remover}");
    }
}

#[test]
fn test_newline_only_and_deletion_only_commits_attest_nothing() {
    for remover in ["mock_known_human", "mock_ai"] {
        for (before, after) in [
            ("one\nlast\n", "one\nlast"),
            ("one\nlast", "one\nlast\n"),
            ("one\nlast\ngone", "one\nlast"),
        ] {
            let repo = TestRepo::new();
            write_as(&repo, before, "mock_known_human");
            repo.stage_all_and_commit("Base").unwrap();
            write_as(&repo, after, remover);
            let commit = repo
                .stage_all_and_commit("Newline or deletion only")
                .unwrap();
            assert_eq!(
                commit.authorship_log.attestations.len(),
                0,
                "{before:?} -> {after:?} as {remover}"
            );
        }
    }
}

fn attested_lines(commit: &crate::repos::test_repo::NewCommit) -> Vec<u32> {
    let mut lines: Vec<u32> = commit
        .authorship_log
        .attestations
        .iter()
        .flat_map(|file| &file.entries)
        .flat_map(|entry| &entry.line_ranges)
        .flat_map(|range| range.expand())
        .collect();
    lines.sort_unstable();
    lines
}

#[test]
fn test_append_after_committed_unterminated_line_attests_only_the_new_line() {
    // Git reports the old last line as changed in the second commit. Neither the appending
    // checkpoint nor commit-time recovery (which extends to adjacent lines) may claim it.
    for (base, appender) in [
        ("mock_known_human", "mock_ai"),
        ("mock_ai", "mock_known_human"),
    ] {
        let repo = TestRepo::new();
        write_as(&repo, "one\nlast", base);
        repo.stage_all_and_commit("Base").unwrap();
        write_as(&repo, "one\nlast\nadded\n", appender);
        let commit = repo.stage_all_and_commit("Append").unwrap();
        assert_eq!(attested_lines(&commit), [3], "{base} then {appender}");
    }
}

#[test]
fn test_ai_lines_around_committed_human_final_line_do_not_claim_it() {
    // Both neighbours belong to one AI session, so gap filling would claim the line too.
    let repo = TestRepo::new();
    write_as(&repo, "one\nlast", "mock_known_human");
    repo.stage_all_and_commit("Base").unwrap();
    write_as(&repo, "one\nbefore\nlast\nafter\n", "mock_ai");
    let commit = repo.stage_all_and_commit("Insert around").unwrap();
    assert_eq!(attested_lines(&commit), [2, 4]);
}

#[test]
fn test_duplicate_of_committed_human_final_line_keeps_the_ai_copy() {
    // The AI adds a block that ends like the file does. Only the old `}` stays unattested.
    for (after, expected) in [
        ("a\nfn x {\n}\n}\n", [2, 3]), // inserted before the final `}`
        ("a\n}\nfn x {\n}\n", [3, 4]), // appended after it
    ] {
        let repo = TestRepo::new();
        write_as(&repo, "a\n}", "mock_known_human");
        repo.stage_all_and_commit("Base").unwrap();
        write_as(&repo, after, "mock_ai");
        let commit = repo.stage_all_and_commit("Add block").unwrap();
        assert_eq!(attested_lines(&commit), expected, "{after:?}");
    }
}

#[test]
fn test_ai_reorder_of_human_final_lines_keeps_the_ai_claim() {
    // Both old lines match an added line, but a checkpoint gave one of them to the AI.
    let repo = TestRepo::new();
    write_as(&repo, "Y\nX", "mock_known_human");
    repo.stage_all_and_commit("Base").unwrap();
    write_as(&repo, "X\nY", "mock_ai");
    let commit = repo.stage_all_and_commit("Reorder").unwrap();
    assert_eq!(attested_lines(&commit).len(), 1);
}

#[test]
fn test_duplicate_final_lines_across_checkpoints_follow_the_checkpoints() {
    let repo = TestRepo::new();
    write_as(&repo, "a\n}", "mock_known_human");
    repo.stage_all_and_commit("Base").unwrap();
    write_as(&repo, "a\n}\nfn x {\n}\n", "mock_ai");
    write_as(&repo, "a\nfn y {\n}\n}\nfn x {\n}\n", "mock_ai");
    let commit = repo.stage_all_and_commit("Blocks around").unwrap();
    assert_eq!(attested_lines(&commit), [2, 3, 5, 6]);
}

#[test]
fn test_ai_append_after_committed_ai_line_keeps_it_ai() {
    let repo = TestRepo::new();
    write_as(&repo, "one\nlast", "mock_ai");
    repo.stage_all_and_commit("Base").unwrap();
    write_as(&repo, "one\nlast\nadded\n", "mock_ai");
    repo.stage_all_and_commit("Append").unwrap();
    repo.filename(FILE).assert_lines_and_blame(crate::lines![
        "one".ai(),
        "last".ai(),
        "added".ai(),
    ]);
}

crate::reuse_tests_in_worktree!(
    test_human_append_after_unterminated_ai_line_keeps_ai_owner,
    test_ai_append_after_unterminated_human_line_keeps_human_owner,
    test_removing_final_newline_before_commit_keeps_owners,
    test_newline_only_and_deletion_only_commits_attest_nothing,
    test_append_after_committed_unterminated_line_attests_only_the_new_line,
    test_ai_lines_around_committed_human_final_line_do_not_claim_it,
    test_duplicate_of_committed_human_final_line_keeps_the_ai_copy,
    test_ai_reorder_of_human_final_lines_keeps_the_ai_claim,
    test_duplicate_final_lines_across_checkpoints_follow_the_checkpoints,
    test_ai_append_after_committed_ai_line_keeps_it_ai,
);
