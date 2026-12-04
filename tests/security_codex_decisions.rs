//! A person's approvals and refusals in Codex: the question from its
//! `PermissionRequest` hook, and what became of that command in its rollout.
//! The line shapes are those of Codex 0.169 (lab capture, 4 December 2026).

#[path = "support/security_v2_schema.rs"]
mod security_v2_schema;

use chrono::{DateTime, Duration, TimeZone, Utc};
use git_ai::metrics::delivery::MetricDeliveryHealthBinding;
use git_ai::security::activation::{
    LeaseSnapshot, SecurityLeaseContext, UNAVAILABLE_LEASE_CONTEXT,
};
use git_ai::security::codex_decisions::{command_hash, poll_codex_decisions};
use git_ai::security::delivery_queue::{PermissionRequest, SecurityRecordQueue, ToolCall};
use git_ai::security::records::{PermissionJoinTracker, SecurityDataSettings};
use security_v2_schema::{fixture, validates};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

const SESSION: &str = "01a240b1-655b-7353-9511-ba33c8511fbb";
const TURN: &str = "turn-1";

fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 4, 10, 0, 0).unwrap()
}

fn at(seconds: i64) -> String {
    (start() + Duration::seconds(seconds)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

struct Lease;

impl SecurityLeaseContext for Lease {
    fn current(&self) -> Option<LeaseSnapshot> {
        Some(LeaseSnapshot {
            lease_id: "lease-codex".into(),
            bundle_digest: "a".repeat(64),
            issued_at: start(),
            expires_at: start() + Duration::days(30),
            data_settings: SecurityDataSettings::ALL_OFF,
        })
    }

    fn lease_at(&self, at: DateTime<Utc>) -> Option<LeaseSnapshot> {
        self.current()
            .filter(|lease| lease.issued_at <= at && at < lease.expires_at)
    }

    fn issued(&self, _: &str) -> Option<LeaseSnapshot> {
        self.current()
    }
}

struct Codex {
    temp: tempfile::TempDir,
    queue: SecurityRecordQueue,
    binding: MetricDeliveryHealthBinding,
    sizes_read: BTreeMap<PathBuf, u64>,
}

impl Codex {
    fn new() -> Self {
        let temp = tempfile::TempDir::new().unwrap();
        let queue = SecurityRecordQueue::open_at_path(&temp.path().join("queue.db")).unwrap();
        Self {
            temp,
            queue,
            binding: MetricDeliveryHealthBinding {
                tenant_id: "tenant".into(),
                api_base_url: "https://trackai.example".into(),
                credential_key_id: "ABCDEFGHIJKLMNOP".into(),
            },
            sizes_read: BTreeMap::new(),
        }
    }

    fn rollout(&self) -> PathBuf {
        self.temp.path().join("rollout.jsonl")
    }

    /// Codex asks about `command`; its hook knows the tool call only if Git AI does.
    fn asks_in(&mut self, turn: &str, command: &str, seconds: i64, tool_call_id: Option<&str>) {
        self.queue
            .record_permission_requests(&[PermissionRequest {
                row_id: 0,
                rollout_path: self.rollout(),
                session_id: SESSION.into(),
                turn_id: turn.into(),
                tool_name: tool_name(command).into(),
                command_hash: (tool_name(command) == "Bash").then(|| command_hash(command)),
                tool_call_id: tool_call_id.map(str::to_string),
                requested_at: start() + Duration::seconds(seconds),
                outcome: None,
            }])
            .unwrap();
    }

    fn asks(&mut self, command: &str, seconds: i64) {
        self.asks_in(
            TURN,
            command,
            seconds,
            Some(&format!("exec-{command}").replace(' ', "-")),
        );
    }

    fn writes(&self, lines: &[Value]) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.rollout())
            .unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    fn poll_after(&mut self, leases: &dyn SecurityLeaseContext, quiet_secs: i64) {
        let modified = start() + Duration::hours(1);
        std::fs::File::options()
            .append(true)
            .open(self.rollout())
            .and_then(|file| file.set_modified(modified.into()))
            .unwrap();
        poll_codex_decisions(
            &mut self.queue,
            leases,
            Some(&self.binding),
            &mut PermissionJoinTracker::default(),
            &mut self.sizes_read,
            (modified.timestamp() + quiet_secs) as u64,
        )
        .unwrap();
    }

    fn poll(&mut self) {
        self.poll_after(&Lease, 61);
    }

    fn uploads(&mut self) -> Vec<Value> {
        let queued = self.queue.dequeue_pending(1_000, 4_000_000_000).unwrap();
        let ids = queued.iter().map(|record| record.id).collect::<Vec<_>>();
        self.queue.delete(&ids).unwrap();
        let schema = fixture("security-upload-v2.schema.json");
        queued
            .into_iter()
            .map(|record| {
                assert!(!record.projection_json.contains("mkdir "));
                let json: Value = serde_json::from_str(&record.projection_json).unwrap();
                let upload =
                    json!({"schema_version": "trackai.security-upload/2", "records": [json]});
                assert!(validates(&schema, &upload), "{json}");
                json
            })
            .collect()
    }

    fn outcomes(&mut self) -> Vec<String> {
        self.poll();
        self.uploads()
            .iter()
            .map(|record| record["outcome"].as_str().unwrap().to_string())
            .collect()
    }

    fn counter(&self, name: &str) -> i64 {
        git_ai::sqlite::open_with_memory_limits(self.temp.path().join("queue.db"))
            .unwrap()
            .query_row(
                "SELECT COALESCE(SUM(value),0) FROM security_shipper_counters WHERE name=?1",
                [name],
                |row| row.get(0),
            )
            .unwrap()
    }
}

fn tool_name(command: &str) -> &str {
    if command.starts_with("mkdir") {
        "Bash"
    } else {
        command
    }
}

fn event(turn: &str, seconds: i64, mut payload: Value) -> Value {
    payload["turn_id"] = json!(turn);
    json!({"timestamp": at(seconds), "type": "event_msg", "payload": payload})
}

fn turn_starts(turn: &str, reviewer: &str) -> [Value; 2] {
    [
        event(turn, 0, json!({"type": "task_started"})),
        json!({"timestamp": at(0), "type": "turn_context", "payload": {
            "turn_id": turn, "approval_policy": "on-request", "approvals_reviewer": reviewer}}),
    ]
}

fn ran(turn: &str, command: &str, seconds: i64, status: &str) -> Value {
    event(
        turn,
        seconds,
        json!({"type": "item_completed", "item": {
            "type": "CommandExecution", "id": format!("exec-{command}").replace(' ', "-"),
            "command": ["/bin/zsh", "-lc", command], "status": status,
            "aggregated_output": "mkdir: never upload"}}),
    )
}

fn stopped(turn: &str, seconds: i64) -> Value {
    event(
        turn,
        seconds,
        json!({"type": "turn_aborted", "reason": "interrupted"}),
    )
}

fn finished(turn: &str, seconds: i64) -> Value {
    event(turn, seconds, json!({"type": "task_complete"}))
}

#[test]
fn an_approved_and_a_refused_command_are_joined_to_their_exact_tool_calls() {
    let mut codex = Codex::new();
    let calls = ["exec-mkdir-a", "exec-mkdir-b"].map(|id| ToolCall {
        session_id: SESSION.into(),
        tool_call_id: id.into(),
        called_at: start() + Duration::seconds(1),
    });
    codex.queue.record_tool_calls(&calls).unwrap();
    codex.asks("mkdir a", 2);
    codex.asks("mkdir b", 10);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[ran(TURN, "mkdir a", 5, "completed"), stopped(TURN, 12)]);
    codex.poll();

    let records = codex.uploads();
    assert_eq!(records.len(), 2);
    for (record, (outcome, id, seconds)) in records.iter().zip([
        ("approved", "exec-mkdir-a", 5),
        ("denied", "exec-mkdir-b", 12),
    ]) {
        assert_eq!(record["outcome"], outcome);
        assert_eq!(record["join"], "exact");
        assert_eq!(record["tool_call_id"], id);
        assert_eq!(record["session_id"], SESSION);
        assert_eq!(record["source_agent"], "codex");
        assert_eq!(record["tool_name"], "Bash");
        assert_eq!(record["timestamp"], at(seconds));
    }
}

#[test]
fn a_refusal_without_a_known_tool_call_is_sent_without_a_join() {
    let mut codex = Codex::new();
    codex.asks_in(TURN, "mkdir a", 2, None);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[stopped(TURN, 12)]);
    codex.poll();
    let records = codex.uploads();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["outcome"], "denied");
    assert_eq!(records[0]["join"], "unavailable");
    assert!(records[0].get("tool_call_id").is_none());
}

#[test]
fn codexs_own_reviewer_is_not_a_person() {
    for reviewer in ["auto_review", "guardian_subagent"] {
        let mut codex = Codex::new();
        codex.asks("mkdir a", 2);
        codex.writes(&turn_starts(TURN, reviewer));
        codex.writes(&[ran(TURN, "mkdir a", 5, "completed"), finished(TURN, 6)]);
        assert!(codex.outcomes().is_empty());
        assert_eq!(codex.counter("codex_decision_automatic"), 1);
    }
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.writes(&turn_starts(TURN, "a-new-reviewer"));
    codex.writes(&[ran(TURN, "mkdir a", 5, "completed"), finished(TURN, 6)]);
    assert!(codex.outcomes().is_empty());
    assert_eq!(codex.counter("codex_decision_unproven"), 1);
}

#[test]
fn stopping_a_turn_is_a_refusal_only_for_the_one_command_that_was_asked_about() {
    // The command ran, and was stopped by Esc.
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[stopped(TURN, 12), ran(TURN, "mkdir a", 13, "failed")]);
    assert!(codex.outcomes().is_empty());

    // Two questions were open, and the person may have seen only one.
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.asks("mkdir b", 2);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[stopped(TURN, 12)]);
    assert!(codex.outcomes().is_empty());
    assert_eq!(codex.counter("codex_decision_unproven"), 2);

    // A question about another tool may have been the one on screen.
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.asks("apply_patch", 2);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[stopped(TURN, 12)]);
    assert!(codex.outcomes().is_empty());

    // Another turn was stopped.
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[stopped("turn-2", 12)]);
    assert!(codex.outcomes().is_empty());

    // The turn ended for another reason.
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[event(
        TURN,
        12,
        json!({"type": "turn_aborted", "reason": "budget_limited"}),
    )]);
    assert!(codex.outcomes().is_empty());
}

#[test]
fn a_run_before_the_question_is_not_an_approval() {
    let mut codex = Codex::new();
    codex.asks("mkdir a", 10);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[ran(TURN, "mkdir a", 5, "completed"), stopped(TURN, 12)]);
    assert_eq!(codex.outcomes(), ["denied"]);
}

#[test]
fn an_approved_command_that_fails_by_itself_was_still_approved() {
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[ran(TURN, "mkdir a", 5, "failed"), finished(TURN, 6)]);
    assert_eq!(codex.outcomes(), ["approved"]);
}

#[test]
fn an_answer_codex_may_have_remembered_is_not_counted_again() {
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.asks_in("turn-2", "mkdir a", 20, None);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[ran(TURN, "mkdir a", 5, "completed"), finished(TURN, 6)]);
    codex.writes(&turn_starts("turn-2", "user"));
    codex.writes(&[
        ran("turn-2", "mkdir a", 21, "completed"),
        finished("turn-2", 22),
    ]);
    assert_eq!(codex.outcomes(), ["approved"]);
    assert_eq!(codex.counter("codex_decision_unproven"), 1);

    // A refusal is never remembered, so a later yes is a new answer.
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.asks_in("turn-2", "mkdir a", 20, None);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[stopped(TURN, 6)]);
    codex.writes(&turn_starts("turn-2", "user"));
    codex.writes(&[
        ran("turn-2", "mkdir a", 21, "completed"),
        finished("turn-2", 22),
    ]);
    assert_eq!(codex.outcomes(), ["denied", "approved"]);
}

#[test]
fn an_open_question_waits_and_each_answer_is_sent_once() {
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.writes(&turn_starts(TURN, "user"));
    assert!(codex.outcomes().is_empty());
    assert_eq!(codex.counter("codex_decision_unproven"), 0);

    codex.writes(&[stopped(TURN, 12)]);
    // A stopped command's own record may still follow.
    codex.poll_after(&Lease, 30);
    assert!(codex.uploads().is_empty());

    // The daemon restarted.
    codex.sizes_read.clear();
    codex.queue = SecurityRecordQueue::open_at_path(&codex.temp.path().join("queue.db")).unwrap();
    assert_eq!(codex.outcomes(), ["denied"]);
    codex.sizes_read.clear();
    assert!(codex.outcomes().is_empty());
}

#[test]
fn a_question_late_in_a_long_rollout_is_answered() {
    let mut codex = Codex::new();
    for turn in 0..3 {
        let turn = format!("turn-{turn}");
        let command = format!("mkdir {turn}");
        codex.asks_in(&turn, &command, 2, None);
        codex.writes(&turn_starts(&turn, "user"));
        codex.writes(&vec![
            event(&turn, 3, json!({"type": "agent_message"}));
            1_200
        ]);
        codex.writes(&[ran(&turn, &command, 5, "completed")]);
        assert_eq!(codex.outcomes(), ["approved"]);
        codex.writes(&[finished(&turn, 6)]);
    }
}

#[test]
fn nothing_is_read_without_an_active_lease_and_old_questions_are_deleted() {
    let mut codex = Codex::new();
    codex.asks("mkdir a", 2);
    codex.writes(&turn_starts(TURN, "user"));
    codex.writes(&[stopped(TURN, 12)]);
    codex.poll_after(&UNAVAILABLE_LEASE_CONTEXT, 61);
    assert!(codex.uploads().is_empty());
    codex.poll_after(&Lease, 30 * 24 * 3600);
    assert!(codex.uploads().is_empty());
    assert!(
        codex
            .queue
            .permission_requests(&codex.rollout())
            .unwrap()
            .is_empty()
    );
}
