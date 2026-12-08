use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use crate::test_utils::{extract_json_object, isolated_metrics_db_path};
use chrono::NaiveDate;
use serde_json::Value;
use std::time::{Duration, Instant};

fn seed_ai_commit(repo: &TestRepo) {
    let mut file = repo.filename("app.rs");
    file.set_contents(crate::lines!["fn main() {}", "let answer = 42;".ai()]);
    repo.stage_all_and_commit("AI commit")
        .expect("AI commit should succeed");
    file.assert_committed_lines(crate::lines![
        "fn main() {}".human(),
        "let answer = 42;".ai()
    ]);
}

/// Run `git-ai usage` with the metrics DB pointed at the daemon's isolated path,
/// retrying until the just-committed activity is persisted or the deadline passes.
fn usage_json(repo: &TestRepo, metrics_db_path: &str, extra_args: &[&str]) -> Value {
    let mut args = vec!["usage"];
    args.extend_from_slice(extra_args);
    args.push("--json");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        repo.sync_daemon_force();
        let result =
            repo.git_ai_with_env(&args, &[("GIT_AI_TEST_METRICS_DB_PATH", metrics_db_path)]);
        if let Ok(output) = &result {
            let json = extract_json_object(output);
            if let Ok(value) = serde_json::from_str::<Value>(&json) {
                return value;
            }
        }

        if Instant::now() >= deadline {
            panic!("usage {args:?} did not return activity data: {result:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The window spans `calendar_start` to `calendar_end` as local dates. A fixed
/// `days * 86400` second subtraction lands on the same wall-clock time N days back,
/// so the span is N days except within an hour of midnight on a DST-transition day,
/// where it can shift by one. Callers assert a `[N - 1, N]` range to tolerate that.
fn window_span_days(value: &Value) -> i64 {
    let parse = |key: &str| {
        let text = value[key].as_str().expect("date field should be a string");
        NaiveDate::parse_from_str(text, "%Y-%m-%d").expect("date field should parse")
    };
    (parse("calendar_end") - parse("calendar_start")).num_days()
}

fn assert_window(value: &Value, expected_label: &str, expected_days: i64) {
    assert_eq!(value["period_label"].as_str().unwrap(), expected_label);
    let span = window_span_days(value);
    assert!(
        (expected_days - 1..=expected_days).contains(&span),
        "expected a {expected_days}-day window (tolerating one DST day), got span {span}"
    );
}

#[test]
fn usage_period_valid_tokens_report_their_label_and_window() {
    let (_metrics_db_dir, metrics_db_path) = isolated_metrics_db_path();
    let repo =
        TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", metrics_db_path.as_str())]);
    seed_ai_commit(&repo);
    let cases = [
        ("1d", "last 24 hours", 1),
        ("3d", "last 3 days", 3),
        ("7d", "last 7 days", 7),
        ("30d", "last 30 days", 30),
    ];

    for (token, expected_label, expected_days) in cases {
        let value = usage_json(&repo, &metrics_db_path, &["--period", token]);
        assert_window(&value, expected_label, expected_days);
    }
}

#[test]
fn usage_period_accepts_the_equals_form() {
    let (_metrics_db_dir, metrics_db_path) = isolated_metrics_db_path();
    let repo =
        TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", metrics_db_path.as_str())]);
    seed_ai_commit(&repo);

    let value = usage_json(&repo, &metrics_db_path, &["--period=3d"]);

    assert_window(&value, "last 3 days", 3);
}

#[test]
fn usage_without_period_defaults_to_thirty_day_window() {
    let (_metrics_db_dir, metrics_db_path) = isolated_metrics_db_path();
    let repo =
        TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", metrics_db_path.as_str())]);
    seed_ai_commit(&repo);

    let value = usage_json(&repo, &metrics_db_path, &[]);

    assert_window(&value, "last 30 days", 30);
}

#[test]
fn usage_period_invalid_token_exits_nonzero_with_message() {
    let repo = TestRepo::new();

    let result = repo.git_ai(&["usage", "--period", "90d"]);

    let err = result.expect_err("an invalid --period value should exit non-zero");
    assert!(
        err.contains("Invalid --period value: 90d. Expected one of 1d, 3d, 7d, 30d."),
        "unexpected error output: {err}"
    );
}

#[test]
fn usage_period_missing_value_exits_nonzero_with_message() {
    let repo = TestRepo::new();

    let result = repo.git_ai(&["usage", "--period"]);

    let err = result.expect_err("a missing --period value should exit non-zero");
    assert!(
        err.contains("Missing value for --period."),
        "unexpected error output: {err}"
    );
}

fn usage_token_revision(
    ts: u32,
    repo_url: Option<&str>,
    sequence: u64,
    input: u64,
    cost_micro_usd: u64,
) -> git_ai::metrics::MetricEvent {
    use git_ai::metrics::events::TokenUsageValues;
    use git_ai::metrics::{EventAttributes, MetricEvent, PosEncoded};

    let output = input / 5;
    let cache_read = input * 3 / 10;
    let cache_write = input * 2 / 5;
    let values = TokenUsageValues::new()
        .bucket_ts(u64::from(ts) / 300 * 300)
        .input_tokens(input)
        .output_tokens(output)
        .cache_read_tokens(cache_read)
        .cache_write_tokens(cache_write)
        .total_tokens(input + output + cache_read + cache_write)
        .est_cost_micro_usd(cost_micro_usd)
        .emitted_seq(sequence)
        .message_count(1)
        .speed(0);
    let mut attrs = EventAttributes::with_version("test")
        .tool("claude")
        .model("claude-sonnet-4-6")
        .session_id("revision-session");
    if let Some(url) = repo_url {
        attrs = attrs.repo_url(url);
    }
    MetricEvent::with_timestamp(ts, &values, attrs.to_sparse())
}

fn persist_usage_events(db_path: &str, events: &[git_ai::metrics::MetricEvent]) {
    use git_ai::metrics::db::MetricsDatabase;
    use std::path::Path;

    let events: Vec<String> = events
        .iter()
        .map(|event| serde_json::to_string(event).unwrap())
        .collect();
    MetricsDatabase::open_at_path(Path::new(db_path))
        .unwrap()
        .insert_events(&events)
        .unwrap();
}

fn assert_repository_costs(value: &Value, expected: &[(&str, f64)]) {
    use std::collections::BTreeMap;
    let actual: BTreeMap<&str, f64> = value["repos"]
        .as_array()
        .unwrap()
        .iter()
        .map(|repo| {
            (
                repo["repo_url"].as_str().unwrap(),
                repo["estimated_cost_usd"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(actual, expected.iter().copied().collect());
}

#[test]
fn usage_authoritative_revisions_follow_repository_changes() {
    use git_ai::metrics::events::SessionEventValues;
    use git_ai::metrics::{EventAttributes, MetricEvent, PosEncoded};

    let (_dir, db) = isolated_metrics_db_path();
    let repo = TestRepo::new();
    let ts = (chrono::Utc::now().timestamp() - 600) as u32;
    let a = "https://github.com/acme/before";
    let b = "https://github.com/acme/after";
    let c = "https://github.com/acme/tied";
    // Keep non-token activity so a zero correction can still return a JSON report.
    let session = MetricEvent::with_timestamp(
        ts,
        &SessionEventValues::new(
            serde_json::json!({"type":"assistant", "message":{"role":"assistant", "content":[]}}),
        ),
        EventAttributes::with_version("test")
            .tool("claude")
            .session_id("revision-session")
            .repo_url(a)
            .to_sparse(),
    );
    let stale = usage_token_revision(ts, Some(a), 1, 100, 1_250_000);
    persist_usage_events(
        &db,
        &[
            session,
            stale.clone(),
            usage_token_revision(ts, Some(b), 2, 150, 2_000_000),
            stale,
        ],
    );

    let value = usage_json(&repo, &db, &[]);
    assert_eq!(value["tokens"]["input"], 150);
    assert_eq!(value["tokens"]["output"], 30);
    assert_eq!(value["tokens"]["cache_read"], 45);
    assert_eq!(value["tokens"]["cache_creation"], 60);
    assert_eq!(value["tokens"]["estimated_cost_usd"], 2.0);
    assert_repository_costs(&value, &[(a, 0.0), (b, 2.0)]);

    // Preserve the existing last-row tie rule when emitted_seq is equal.
    persist_usage_events(&db, &[usage_token_revision(ts, Some(c), 2, 160, 2_500_000)]);
    let value = usage_json(&repo, &db, &[]);
    assert_eq!(value["tokens"]["input"], 160);
    assert_repository_costs(&value, &[(a, 0.0), (c, 2.5)]);

    let unscoped = usage_token_revision(ts, None, 3, 200, 3_000_000);
    persist_usage_events(&db, std::slice::from_ref(&unscoped));
    let value = usage_json(&repo, &db, &[]);
    assert_eq!(value["tokens"]["input"], 200);
    assert_eq!(value["tokens"]["estimated_cost_usd"], 3.0);
    assert_repository_costs(&value, &[(a, 0.0)]);

    // A lower revision arriving after the zero correction must not revive spend.
    persist_usage_events(&db, &[usage_token_revision(ts, Some(b), 4, 0, 0), unscoped]);
    let value = usage_json(&repo, &db, &[]);
    assert_eq!(value["tokens"]["input"], 0);
    assert_eq!(value["tokens"]["output"], 0);
    assert_eq!(value["tokens"]["cache_read"], 0);
    assert_eq!(value["tokens"]["cache_creation"], 0);
    assert_eq!(value["tokens"]["estimated_cost_usd"], 0.0);
    assert_repository_costs(&value, &[(a, 0.0), (b, 0.0)]);
}

#[test]
fn usage_authoritative_revisions_preserve_bucket_keys_and_committed_activity() {
    use git_ai::metrics::attrs::attr_pos;
    use git_ai::metrics::events::token_usage_pos;

    let (_dir, db) = isolated_metrics_db_path();
    let repo = TestRepo::new_with_daemon_env(&[("GIT_AI_TEST_METRICS_DB_PATH", &db)]);
    let a = "https://github.com/acme/before";
    let b = "https://github.com/acme/after";
    repo.git(&["remote", "add", "origin", a]).unwrap();
    let path = repo.path().join("revision.rs");
    std::fs::write(&path, "fn main() {}\n").unwrap();
    repo.git_ai(&["checkpoint", "mock_known_human", "revision.rs"])
        .unwrap();
    crate::test_utils::codex_checkpoint(
        &repo,
        &path,
        "real-usage-session",
        "PreToolUse",
        "usage-edit",
    );
    std::fs::write(&path, "fn main() {}\nlet answer = 42;\n").unwrap();
    crate::test_utils::codex_checkpoint(
        &repo,
        &path,
        "real-usage-session",
        "PostToolUse",
        "usage-edit",
    );
    repo.stage_all_and_commit("Authoritative usage fixture")
        .unwrap();
    repo.filename("revision.rs")
        .assert_committed_lines(crate::lines![
            "fn main() {}".human(),
            "let answer = 42;".ai()
        ]);
    repo.git_ai(&["await", "--timeout", "60"]).unwrap();

    let ts = (chrono::Utc::now().timestamp() - 600) as u32;
    let old = usage_token_revision(ts, Some(a), 1, 100, 1_250_000);
    let mut model = old.clone();
    model.attrs.insert(
        attr_pos::MODEL.to_string(),
        serde_json::json!("other-model"),
    );
    let mut session = old.clone();
    session.attrs.insert(
        attr_pos::SESSION_ID.to_string(),
        serde_json::json!("other-session"),
    );
    let mut speed = old.clone();
    speed
        .values
        .insert(token_usage_pos::SPEED.to_string(), serde_json::json!(1));
    let mut bucket = old.clone();
    bucket.values.insert(
        token_usage_pos::BUCKET_TS.to_string(),
        serde_json::json!((u64::from(ts) / 300 * 300) - 300),
    );
    persist_usage_events(
        &db,
        &[
            old,
            usage_token_revision(ts, Some(b), 2, 150, 2_000_000),
            model,
            session,
            speed,
            bucket,
        ],
    );
    let value = usage_json(&repo, &db, &[]);
    assert_eq!(value["tokens"]["input"], 550);
    assert_eq!(value["tokens"]["output"], 110);
    assert_eq!(value["tokens"]["cache_read"], 165);
    assert_eq!(value["tokens"]["cache_creation"], 220);
    assert_eq!(value["tokens"]["estimated_cost_usd"], 7.0);
    assert_eq!(value["tokens"]["by_model"].as_array().unwrap().len(), 2);
    assert_repository_costs(&value, &[(a, 5.0), (b, 2.0)]);
    assert_eq!(value["commits"]["total"], 1);
    assert_eq!(value["commits"]["ai_lines"], 1);
    assert_eq!(value["commits"]["human_lines"], 1);
    assert_eq!(value["checkpoints"]["ai_lines_added"], 1);
    assert_eq!(
        value["repos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["repo_url"] == a)
            .unwrap()["ai_lines"],
        1
    );
    assert_eq!(
        value["calendar"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["estimated_cost_usd"].as_f64().unwrap())
            .sum::<f64>(),
        7.0
    );
}
