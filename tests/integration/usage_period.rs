use crate::repos::test_file::ExpectedLineExt;
use crate::repos::test_repo::TestRepo;
use crate::test_utils::{extract_json_object, isolated_metrics_db_path};
use chrono::NaiveDate;
use serde_json::Value;
use std::time::{Duration, Instant};

#[test]
fn usage_retention_warns_about_older_versions_for_custom_limits() {
    let (_dir, path) = isolated_metrics_db_path();
    let repo = TestRepo::new_with_daemon_scope(crate::repos::test_repo::DaemonTestScope::NoDaemon);
    let check = |args: &[&str], stdout: &str, warn: bool| {
        let out = repo
            .git_ai_command_without_pre_sync_for_test(
                &["usage"],
                &[("GIT_AI_TEST_METRICS_DB_PATH", path.as_str())],
            )
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        assert_eq!(String::from_utf8(out.stdout).unwrap(), stdout, "{args:?}");
        let stderr = String::from_utf8(out.stderr).unwrap();
        for line in [
            "Update every copy of Git AI that shares this metrics file.",
            "Older versions ignore the saved limit and delete records older than 365 days.",
        ] {
            assert_eq!(stderr.contains(line), warn, "{args:?}");
        }
    };

    check(&["--help"], "", true);
    check(&["retention", "7"], "7 days (saved)\n", true);
    check(&["retention"], "7 days (saved)\n", true);
    check(&["retention", "730"], "730 days (saved)\n", true);
    check(&["retention", "show"], "730 days (saved)\n", true);
    check(&["retention", "365"], "365 days (saved)\n", false);
    check(&["retention", "reset"], "365 days (default)\n", false);
    check(&["retention", "show"], "365 days (default)\n", false);
}

#[test]
fn usage_retention_is_shared_and_reset_keeps_the_history_warning() {
    let (_dir, path) = isolated_metrics_db_path();
    let repo = TestRepo::new_with_daemon_scope(crate::repos::test_repo::DaemonTestScope::NoDaemon);
    let run = |args: &[&str]| {
        repo.git_ai_command_without_pre_sync_for_test(
            &["usage"],
            &[("GIT_AI_TEST_METRICS_DB_PATH", path.as_str())],
        )
        .args(args)
        .output()
        .unwrap()
    };
    let check = |arg: &str, expected: &str| {
        let out = run(&["retention", arg]);
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
        String::from_utf8(out.stderr).unwrap()
    };

    for value in ["0", "-7", "+7", "7.5", "4294967296"] {
        assert!(!run(&["retention", value]).status.success());
    }
    assert!(!run(&["retention", "7", "reset"]).status.success());
    check("show", "365 days (default)");
    check("reset", "365 days (default)");
    assert!(!std::path::Path::new(&path).exists());

    let mut live = git_ai::metrics::db::MetricsDatabase::open_at_path(path.as_ref()).unwrap();
    assert!(check("7", "7 days (saved)").contains("pending uploads"));
    check("show", "7 days (saved)");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let dollar = |days: u64| {
        let ts = now - days * 86_400;
        serde_json::json!({"t": ts, "e": 9, "v": {"0": ts / 300 * 300, "7": 1_000_000}, "a": {}})
            .to_string()
    };
    live.insert_events(&[dollar(10), dollar(2)]).unwrap();
    assert_eq!(live.count().unwrap(), 1);
    check("reset", "365 days (default)");
    let out = run(&["--json"]);
    assert!(out.status.success());
    let month: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(month["tokens"]["estimated_cost_usd"], 1.0);
    assert!(month["history_warning"].is_string());
    assert_eq!(month["tokens"].get("wow_spend"), Some(&Value::Null));
}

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

#[test]
fn usage_warns_only_for_windows_with_pruned_history() {
    let (_dir, path) = isolated_metrics_db_path();
    let repo = TestRepo::new_with_daemon_scope(crate::repos::test_repo::DaemonTestScope::NoDaemon);
    let run = |args: &[&str]| {
        repo.git_ai_command_without_pre_sync_for_test(
            &["usage"],
            &[("GIT_AI_TEST_METRICS_DB_PATH", path.as_str())],
        )
        .args(args)
        .output()
        .unwrap()
    };
    let report = |period: &str| {
        let out = run(&["--json", "--period", period]);
        assert!(out.status.success());
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let mut db = git_ai::metrics::db::MetricsDatabase::open_at_path(path.as_ref()).unwrap();
    let peer = git_ai::sqlite::open_with_memory_limits(&path).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let seed_pruned = |days: u64| {
        peer.execute(
            "INSERT OR REPLACE INTO schema_metadata (key, value)
             VALUES ('metrics_latest_pruned_event_ts', ?1)",
            [now - days * 86_400],
        )
        .unwrap();
    };

    let fresh = run(&["--json"]);
    assert_eq!(fresh.status.code(), Some(1));
    assert!(fresh.stdout.is_empty());
    seed_pruned(20);
    let empty = run(&["--json"]);
    assert_eq!(empty.status.code(), Some(1));
    let empty: Value = serde_json::from_slice(&empty.stdout).unwrap();
    let warning = empty["history_warning"].as_str().unwrap();
    assert!(warning.contains("incomplete"));
    let text = run(&[]);
    assert_eq!(text.status.code(), Some(1));
    assert!(String::from_utf8(text.stderr).unwrap().contains(warning));

    // A gap earlier in the month leaves the last two weeks comparable.
    let ts = now - 2 * 86_400;
    let event = serde_json::json!({
        "t": ts, "e": 9, "v": {"0": ts / 300 * 300, "7": 1_000_000}, "a": {}
    });
    db.insert_events(&[event.to_string()]).unwrap();
    let month = report("30d");
    assert_eq!(month["history_warning"], warning);
    assert_eq!(month["tokens"]["wow_spend"]["last_week_usd"], 0.0);

    seed_pruned(10);
    let month = report("30d");
    assert_eq!(month["history_warning"], warning);
    assert_eq!(month["tokens"]["estimated_cost_usd"], 1.0);
    assert_eq!(month["tokens"].get("wow_spend"), Some(&Value::Null));
    assert!(report("7d").get("history_warning").is_none());
    let text = run(&[]);
    assert!(text.status.success());
    assert!(String::from_utf8(text.stdout).unwrap().contains(warning));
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
fn usage_default_cleanup_records_the_deleted_event_time() {
    use git_ai::sqlite::open_with_flags_and_memory_limits as open_db;
    use rusqlite::OpenFlags;

    let (_dir, path) = isolated_metrics_db_path();
    // Keep the event time distinct from the five-minute cost bucket.
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() / 300 * 300 + 1;
    let old_ts = now - 370 * 86_400;
    let cost = |ts: u64, micros: u32| {
        serde_json::json!({"t": ts, "e": 9, "v": {"0": ts / 300 * 300, "7": micros}, "a": {}})
            .to_string()
    };
    let events = [cost(old_ts, 2_000_000), cost(now - 2 * 86_400, 1_000_000)];
    let mut db = git_ai::metrics::db::MetricsDatabase::open_at_path(path.as_ref()).unwrap();
    let ids = db.insert_events(&events).unwrap();
    assert_eq!(ids, [1, 2]);
    drop(db);

    let latest: Option<String> = {
        let conn = open_db(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let sql = "SELECT id, event_json, delivered_ts,
                   (SELECT value FROM schema_metadata WHERE key = 'metrics_latest_pruned_event_ts')
                   FROM metrics";
        let mut stmt = conn.prepare(sql).unwrap();
        let mut rows = stmt.query([]).unwrap();
        let row = rows.next().unwrap().expect("recent cost record");
        assert_eq!(row.get::<_, i64>(0).unwrap(), ids[1]);
        assert_eq!(row.get::<_, String>(1).unwrap(), events[1]);
        assert_eq!(row.get::<_, Option<i64>>(2).unwrap(), None);
        let date = row.get(3).unwrap();
        assert!(rows.next().unwrap().is_none());
        date
    };

    let repo = TestRepo::new_with_daemon_scope(crate::repos::test_repo::DaemonTestScope::NoDaemon);
    let out = repo
        .git_ai_command_without_pre_sync_for_test(
            &["usage"],
            &[("GIT_AI_TEST_METRICS_DB_PATH", path.as_str())],
        )
        .arg("--json")
        .output()
        .unwrap();
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["tokens"]["estimated_cost_usd"], 1.0);
    assert_eq!(latest, Some(old_ts.to_string()));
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
