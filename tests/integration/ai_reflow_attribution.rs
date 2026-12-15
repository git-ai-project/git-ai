use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use std::fs;

/// Regression test for AI reflow (line collapse) being incorrectly attributed to human.
///
/// Scenario: Human writes a two-line expression, AI reformats it into a single line.
/// The resulting line should be attributed to AI, not human.
///
/// This uses raw fs::write + checkpoint mock_ai to replicate the exact real-world
/// flow rather than the helper utilities which use a different checkpointing approach.
#[test]
fn test_ai_reflow_two_lines_to_one_attributed_to_ai() {
    let repo = TestRepo::new();
    let file_path = repo.path().join("test_repo.rs");

    // Step 1: Human writes initial content with a two-line chained call.
    // Use checkpoint + stage_all_and_commit so git-ai tracks authorship from the start.
    let initial_content = "\
fn ensure_isolated_process_home() {
    static PROCESS_HOME: OnceLock<std::path::PathBuf> = OnceLock::new();
    PROCESS_HOME.get_or_init(|| {
        let home = std::env::temp_dir()
            .join(format!(\"git-ai-test-home-{}\", std::process::id()));
        fs::create_dir_all(&home).expect(\"create isolated process HOME\");
        home
    });
}
";
    fs::write(&file_path, initial_content).unwrap();
    repo.git_ai(&["checkpoint", "--", "test_repo.rs"]).unwrap();
    repo.stage_all_and_commit("Initial human implementation")
        .unwrap();

    // Step 2: AI reformats the two-line chained call into a single line (reflow)
    let ai_reflowed_content = "\
fn ensure_isolated_process_home() {
    static PROCESS_HOME: OnceLock<std::path::PathBuf> = OnceLock::new();
    PROCESS_HOME.get_or_init(|| {
        let home = std::env::temp_dir().join(format!(\"git-ai-test-home-{}\", std::process::id()));
        fs::create_dir_all(&home).expect(\"create isolated process HOME\");
        home
    });
}
";
    fs::write(&file_path, ai_reflowed_content).unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "test_repo.rs"])
        .unwrap();
    repo.stage_all_and_commit("AI reflows chained call to single line")
        .unwrap();

    // Step 3: Assert the reflowed line is attributed to AI, not human
    let mut file = repo.filename("test_repo.rs");
    file.assert_lines_and_blame(crate::lines![
        "fn ensure_isolated_process_home() {".human(),
        "    static PROCESS_HOME: OnceLock<std::path::PathBuf> = OnceLock::new();".human(),
        "    PROCESS_HOME.get_or_init(|| {".human(),
        "        let home = std::env::temp_dir().join(format!(\"git-ai-test-home-{}\", std::process::id()));".ai(),
        "        fs::create_dir_all(&home).expect(\"create isolated process HOME\");".human(),
        "        home".human(),
        "    });".human(),
        "}".human(),
    ]);
}

/// Inverse regression test: when a human does the same reflow on AI-attributed code,
/// the attribution should remain AI (not switch to human).
///
/// This ensures that formatting scripts or human reflows don't steal AI attribution.
///
/// Intra-commit: AI checkpoint then human checkpoint in the same session
/// (no commit between them), so the working log retains AI attributions and
/// the attribution tracker handles the reflow purely through its own logic.
#[test]
fn test_human_reflow_on_ai_code_retains_ai_attribution() {
    let repo = TestRepo::new();
    let file_path = repo.path().join("test_repo.rs");

    // Step 1: Human writes initial boilerplate (context lines).
    let initial_content = "\
fn ensure_isolated_process_home() {
    static PROCESS_HOME: OnceLock<std::path::PathBuf> = OnceLock::new();
}
";
    fs::write(&file_path, initial_content).unwrap();
    repo.git_ai(&["checkpoint", "--", "test_repo.rs"]).unwrap();
    repo.stage_all_and_commit("Initial human boilerplate")
        .unwrap();

    // Step 2: AI writes a two-line chained call (AI checkpoint, no commit yet)
    let ai_content = "\
fn ensure_isolated_process_home() {
    static PROCESS_HOME: OnceLock<std::path::PathBuf> = OnceLock::new();
    PROCESS_HOME.get_or_init(|| {
        let home = std::env::temp_dir()
            .join(format!(\"git-ai-test-home-{}\", std::process::id()));
        fs::create_dir_all(&home).expect(\"create isolated process HOME\");
        home
    });
}
";
    fs::write(&file_path, ai_content).unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "test_repo.rs"])
        .unwrap();

    // Step 3: Human (or formatter) reflows the AI's two-line call to single line.
    // This is a human checkpoint in the SAME session (no commit between AI and human).
    let human_reflowed_content = "\
fn ensure_isolated_process_home() {
    static PROCESS_HOME: OnceLock<std::path::PathBuf> = OnceLock::new();
    PROCESS_HOME.get_or_init(|| {
        let home = std::env::temp_dir().join(format!(\"git-ai-test-home-{}\", std::process::id()));
        fs::create_dir_all(&home).expect(\"create isolated process HOME\");
        home
    });
}
";
    fs::write(&file_path, human_reflowed_content).unwrap();
    repo.git_ai(&["checkpoint", "--", "test_repo.rs"]).unwrap();
    repo.stage_all_and_commit("Commit with AI content + human reflow")
        .unwrap();

    // Step 4: Assert the reflowed line retains AI attribution
    let mut file = repo.filename("test_repo.rs");
    file.assert_lines_and_blame(crate::lines![
        "fn ensure_isolated_process_home() {".human(),
        "    static PROCESS_HOME: OnceLock<std::path::PathBuf> = OnceLock::new();".human(),
        "    PROCESS_HOME.get_or_init(|| {".ai(),
        "        let home = std::env::temp_dir().join(format!(\"git-ai-test-home-{}\", std::process::id()));".ai(),
        "        fs::create_dir_all(&home).expect(\"create isolated process HOME\");".ai(),
        "        home".ai(),
        "    });".ai(),
        "}".human(),
    ]);
}

/// Regression test that mirrors the Chinese reflow scenario exactly.
///
/// Uses the same two-phase checkpoint approach as set_contents():
/// 1. Human checkpoint with placeholder content
/// 2. AI checkpoint with real content
///
/// Then a human reflows the AI content into multiple lines — intra-commit
/// (no commit between AI and human checkpoints).
///
/// All reflowed lines should retain AI attribution.
#[test]
fn test_human_reflow_of_ai_set_contents_retains_ai() {
    let repo = TestRepo::new();
    let file_path = repo.path().join("reflow.txt");

    // Step 1: Two-phase checkpoint approach (same as set_contents helper):
    //   Phase A: Human checkpoint with placeholder
    let placeholder = "||__AI LINE__ PENDING__||";
    fs::write(&file_path, placeholder).unwrap();
    repo.git(&["add", "-A"]).unwrap();
    repo.git_ai(&["checkpoint", "--", "reflow.txt"]).unwrap();

    //   Phase B: AI checkpoint with real content
    let ai_content = "调用(参数一, 参数二, 参数三)";
    fs::write(&file_path, ai_content).unwrap();
    repo.git(&["add", "-A"]).unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "reflow.txt"])
        .unwrap();

    // Step 2: Human (or formatter) reflows the single AI line into multiple lines.
    // This is a human checkpoint in the SAME session (no commit between AI and human).
    let human_reflowed = "调用(\n  参数一,\n  参数二,\n  参数三\n)";
    fs::write(&file_path, human_reflowed).unwrap();
    repo.git_ai(&["checkpoint", "--", "reflow.txt"]).unwrap();
    repo.stage_all_and_commit("Commit with AI content + human reflow")
        .unwrap();

    // Step 3: All lines should retain AI attribution
    let mut file = repo.filename("reflow.txt");
    file.assert_lines_and_blame(crate::lines![
        "调用(".ai(),
        "  参数一,".ai(),
        "  参数二,".ai(),
        "  参数三".ai(),
        ")".ai(),
    ]);
}

/// Inverse: AI reflows human single-line content into multiple lines.
/// All reflowed lines should be attributed to AI.
///
/// NOTE: This now uses a whitespace-only-change check to detect true reflows
/// vs appends, so it only force-splits when the non-whitespace content matches.
#[test]
fn test_ai_reflow_of_human_content_one_to_many_lines_attributed_to_ai() {
    let repo = TestRepo::new();
    let file_path = repo.path().join("reflow2.txt");

    // Step 1: Human writes single-line content
    let human_content = "call(arg1, arg2, arg3)";
    fs::write(&file_path, human_content).unwrap();
    repo.git_ai(&["checkpoint", "--", "reflow2.txt"]).unwrap();
    repo.stage_all_and_commit("Initial human content").unwrap();

    // Step 2: AI reflows to multiple lines
    let ai_reflowed = "call(\n  arg1,\n  arg2,\n  arg3\n)";
    fs::write(&file_path, ai_reflowed).unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "reflow2.txt"])
        .unwrap();
    repo.stage_all_and_commit("AI reflows to multiple lines")
        .unwrap();

    // Step 3: All lines should be attributed to AI
    let mut file = repo.filename("reflow2.txt");
    file.assert_lines_and_blame(crate::lines![
        "call(".ai(),
        "  arg1,".ai(),
        "  arg2,".ai(),
        "  arg3".ai(),
        ")".ai(),
    ]);
}

#[test]
fn test_uncheckpointed_reflow_preserves_ai_tail() {
    assert_uncheckpointed_reflow_preserves_ai_tail(false);
}

#[test]
fn test_uncheckpointed_reflow_preserves_ai_tail_with_partial_staging() {
    assert_uncheckpointed_reflow_preserves_ai_tail(true);
}

#[test]
fn test_uncheckpointed_reflow_does_not_credit_human_block_to_ai_tail() {
    let repo = TestRepo::new();
    let path = repo.path().join("f.py");
    fs::write(
        &path,
        "items = [alpha, beta, gamma, delta, epsilon, zeta]\n",
    )
    .unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "f.py"])
        .unwrap();
    fs::write(
        &path,
        "items = [alpha, beta, gamma, delta, epsilon, zeta]\nx = 1\ny = 2\nz = 3\n",
    )
    .unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "f.py"]).unwrap();
    fs::write(
        &path,
        "items = [\n    alpha,\n    beta,\n    gamma,\n    delta,\n    epsilon,\n    zeta,\n]\nx = 1\ny = 2\nz = 3\n",
    )
    .unwrap();
    repo.stage_all_and_commit("Commit reformatted human list and AI tail")
        .unwrap();

    repo.filename("f.py").assert_committed_lines(crate::lines![
        "items = [".human(),
        "    alpha,".human(),
        "    beta,".human(),
        "    gamma,".human(),
        "    delta,".human(),
        "    epsilon,".human(),
        "    zeta,".human(),
        "]".human(),
        "x = 1".ai(),
        "y = 2".ai(),
        "z = 3".ai(),
    ]);
}

fn assert_uncheckpointed_reflow_preserves_ai_tail(partial_staging: bool) {
    let repo = TestRepo::new();
    let mut base = repo.filename("base.txt");
    base.set_contents(crate::lines!["base"]);
    repo.stage_all_and_commit("Base commit").unwrap();
    base.assert_committed_lines(crate::lines!["base".human()]);

    let path = repo.path().join("f.py");
    let compact = "items = [alpha_value, beta_value, gamma_value, delta_value, epsilon_value, zeta_value]\nx = 1\ny = 2\nz = 3\n";
    let formatted = "items = [\n    alpha_value,\n    beta_value,\n    gamma_value,\n    delta_value,\n    epsilon_value,\n    zeta_value,\n]\nx = 1\ny = 2\nz = 3\n";
    let unstaged = "extra = 4\n";

    fs::write(
        &path,
        if partial_staging {
            format!("{compact}{unstaged}")
        } else {
            compact.to_string()
        },
    )
    .unwrap();
    repo.git_ai(&["checkpoint", "mock_ai", "f.py"]).unwrap();
    let checkpoints = repo.current_working_logs().read_all_checkpoints().unwrap();
    let checkpoint_author = &checkpoints
        .iter()
        .filter(|checkpoint| checkpoint.kind.is_ai())
        .flat_map(|checkpoint| &checkpoint.entries)
        .find(|entry| entry.file == "f.py")
        .unwrap()
        .line_attributions[0]
        .author_id;

    fs::write(&path, formatted).unwrap();
    repo.git(&["add", "f.py"]).unwrap();
    if partial_staging {
        fs::write(&path, format!("{formatted}{unstaged}")).unwrap();
    }
    let commit = repo.commit("Commit formatted list").unwrap();
    let file_attestation = commit
        .authorship_log
        .attestations
        .iter()
        .find(|file| file.file_path == "f.py")
        .unwrap();
    for line in 9..=11 {
        assert!(
            file_attestation.entries.iter().any(|entry| {
                entry.hash == *checkpoint_author
                    && entry.line_ranges.iter().any(|range| range.contains(line))
            }),
            "unchanged line {line} should retain its checkpoint author: {file_attestation:?}"
        );
    }
    let mut file = repo.filename("f.py");
    let expected = formatted.lines().map(|line| line.ai()).collect::<Vec<_>>();
    file.assert_committed_lines(expected.clone());

    if partial_staging {
        repo.stage_all_and_commit("Commit remaining AI line")
            .unwrap();
        let mut expected = expected;
        expected.push("extra = 4".ai());
        file.assert_committed_lines(expected);
    }
}

crate::reuse_tests_in_worktree!(
    test_ai_reflow_two_lines_to_one_attributed_to_ai,
    test_ai_reflow_of_human_content_one_to_many_lines_attributed_to_ai,
    test_human_reflow_on_ai_code_retains_ai_attribution,
    test_human_reflow_of_ai_set_contents_retains_ai,
);
