//! A person's approvals and denials in Claude Code, from the transcript that its
//! `Stop` hook reports, joined to the tool calls Numbat recorded.

#[path = "support/security_v2_schema.rs"]
mod security_v2_schema;

use chrono::{DateTime, Duration, TimeZone, Utc};
use git_ai::metrics::delivery::MetricDeliveryHealthBinding;
use git_ai::security::activation::{
    LeaseSnapshot, SecurityLeaseContext, UNAVAILABLE_LEASE_CONTEXT,
};
use git_ai::security::claude_decisions::poll_claude_decisions;
use git_ai::security::delivery_queue::SecurityRecordQueue;
use git_ai::security::records::{PermissionJoinTracker, SecurityDataSettings};
use git_ai::security::shipper::poll_security_records;
use security_v2_schema::{fixture, validates};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;

const SESSION: &str = "11111111-2222-4333-8444-555555555555";
const SECRET: &str = "never-upload@example.invalid /private/never-upload";

fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 4, 10, 0, 0).unwrap()
}

fn at(minutes: i64) -> String {
    (start() + Duration::minutes(minutes)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// A lease that starts with the test, so earlier decisions are outside it.
struct Lease;

impl SecurityLeaseContext for Lease {
    fn current(&self) -> Option<LeaseSnapshot> {
        Some(LeaseSnapshot {
            lease_id: "lease-decisions".into(),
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

struct Machine {
    temp: tempfile::TempDir,
    queue: SecurityRecordQueue,
    binding: MetricDeliveryHealthBinding,
}

impl Machine {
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
        }
    }

    fn restart(&mut self) {
        self.queue = SecurityRecordQueue::open_at_path(&self.temp.path().join("queue.db")).unwrap();
    }

    fn append(&self, name: &str, lines: &[Value]) -> PathBuf {
        let path = self.temp.path().join(name);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
        path
    }

    fn numbat(&mut self, lines: &[Value]) {
        let path = self.append("records.ndjson", lines);
        poll_security_records(
            &path,
            &mut self.queue,
            &Lease,
            Some(&self.binding),
            &HashMap::new(),
            &mut PermissionJoinTracker::default(),
            1,
        )
        .unwrap();
    }

    fn turn_ended(&mut self, lines: &[Value]) {
        self.turn_ended_under(&Lease, lines);
    }

    fn turn_ended_under(&mut self, leases: &dyn SecurityLeaseContext, lines: &[Value]) {
        let path = self.append("transcript.jsonl", lines);
        poll_claude_decisions(
            &path,
            &mut self.queue,
            leases,
            Some(&self.binding),
            &mut PermissionJoinTracker::default(),
            1,
        )
        .unwrap();
    }

    /// The records queued since the last call, each checked against the contract.
    fn uploads(&mut self) -> Vec<Value> {
        let queued = self.queue.dequeue_pending(1_000, 1).unwrap();
        let ids = queued.iter().map(|record| record.id).collect::<Vec<_>>();
        self.queue.delete(&ids).unwrap();
        let schema = fixture("security-upload-v2.schema.json");
        queued
            .into_iter()
            .map(|record| {
                assert!(!record.projection_json.contains("never-upload"));
                let json: Value = serde_json::from_str(&record.projection_json).unwrap();
                let upload =
                    json!({"schema_version": "trackai.security-upload/2", "records": [json]});
                assert!(validates(&schema, &upload), "{json}");
                json
            })
            .collect()
    }

    fn outcomes(&mut self) -> Vec<(String, String)> {
        self.uploads()
            .iter()
            .map(|record| {
                let text = |key: &str| record[key].as_str().unwrap_or_default().to_string();
                (text("outcome"), text("join"))
            })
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

fn call(message: &str, id: &str) -> Value {
    json!({
        "type": "assistant", "sessionId": SESSION, "timestamp": at(0),
        "message": {"id": message, "content": [
            {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": SECRET}}
        ]}
    })
}

fn result(id: &str, minutes: i64, fields: Value) -> Value {
    let mut line = json!({
        "type": "user", "sessionId": SESSION, "timestamp": at(minutes), "entrypoint": "cli",
        "cwd": SECRET, "toolUseResult": SECRET,
        "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": SECRET}]}
    });
    for (key, value) in fields.as_object().unwrap() {
        line[key] = value.clone();
    }
    line
}

fn approved_once() -> Value {
    json!({"permissionDecision": {"decision": "accept", "source": "user_temporary",
        "grantScope": "once", "reasonCode": "unknown"}})
}

fn refused() -> Value {
    json!({"toolDenialKind": "user-rejected", "toolDenialBeforeRun": true})
}

fn stopped_at_the_question() -> Value {
    json!({"permissionDecision": {"decision": "reject", "source": "user_abort"},
        "toolDenialKind": "user-rejected", "toolDenialBeforeRun": true})
}

/// The one queued outcome for a single tool call whose result has `fields`.
fn outcome_of(fields: Value) -> Option<String> {
    let mut machine = Machine::new();
    machine.turn_ended(&[call("m1", "toolu_1"), result("toolu_1", 1, fields)]);
    let outcomes = machine.outcomes();
    assert!(outcomes.len() <= 1);
    outcomes.into_iter().next().map(|(outcome, _)| outcome)
}

fn numbat_event(event_type: &str, agent: &str, id: &str, minutes: i64) -> Value {
    json!({
        "schema_version": "0.5.0", "record_type": "event",
        "event_id": format!("{event_type}-{id}-{minutes}"), "event_type": event_type,
        "source_agent": agent, "timestamp": at(minutes), "session_id": SESSION,
        "tool_call_id": id, "tool_name": "Bash", "command": SECRET
    })
}

#[test]
fn a_persons_approval_and_denial_are_joined_to_the_exact_tool_call() {
    let mut machine = Machine::new();
    machine.numbat(&[
        numbat_event("tool.call", "claude-code", "toolu_1", 0),
        numbat_event("tool.call", "claude-code", "toolu_2", 0),
    ]);
    assert!(machine.uploads().is_empty());
    machine.turn_ended(&[
        call("m1", "toolu_1"),
        result("toolu_1", 1, approved_once()),
        call("m2", "toolu_2"),
        result("toolu_2", 2, refused()),
    ]);

    assert_eq!(machine.counter("claude-code_decision_approved_exact"), 1);
    assert_eq!(machine.counter("claude-code_decision_denied_exact"), 1);
    let records = machine.uploads();
    assert_eq!(records.len(), 2);
    for (record, (outcome, id, minutes)) in records
        .iter()
        .zip([("approved", "toolu_1", 1), ("denied", "toolu_2", 2)])
    {
        assert_eq!(record["outcome"], outcome);
        assert_eq!(record["join"], "exact");
        assert_eq!(record["tool_call_id"], id);
        assert_eq!(record["session_id"], SESSION);
        assert_eq!(record["tool_name"], "Bash");
        assert_eq!(record["source_agent"], "claude-code");
        assert_eq!(record["timestamp"], at(minutes));
    }
}

#[test]
fn only_a_persons_answer_counts() {
    let decision = |decision: &str, source: &str| json!({"permissionDecision": {"decision": decision, "source": source}});
    assert_eq!(outcome_of(approved_once()).as_deref(), Some("approved"));
    assert_eq!(outcome_of(refused()).as_deref(), Some("denied"));
    assert_eq!(
        outcome_of(decision("reject", "user_reject")).as_deref(),
        Some("denied")
    );

    // Stopping the turn while this call's question was open.
    let mut stopped = decision("reject", "user_abort");
    stopped["toolDenialKind"] = json!("user-rejected");
    assert_eq!(outcome_of(stopped.clone()).as_deref(), Some("denied"));
    stopped["toolDenialAfterRun"] = json!(true);

    for fields in [
        stopped,
        json!({}),
        decision("accept", "config"),
        decision("reject", "config"),
        decision("accept", "hook"),
        decision("accept", "classifier"),
        decision("accept", "unknown"),
        decision("accept", "a-new-word"),
        // Also recorded when a saved "always allow" answers again.
        decision("accept", "user_permanent"),
        // Stopped, but the line doesn't say that this call was refused.
        decision("reject", "user_abort"),
        // A rule for this session carries the same source as a person's answer.
        json!({"permissionDecision": {"decision": "accept", "source": "user_temporary",
            "reasonType": "rule", "ruleSource": "session"}}),
        json!({"toolDenialKind": "permission-rule", "toolDenialBeforeRun": true}),
        json!({"toolDenialKind": "automode-blocked", "toolDenialBeforeRun": true}),
        json!({"toolDenialKind": "interrupted", "toolDenialBeforeRun": true}),
        json!({"toolDenialKind": "cancelled", "toolDenialBeforeRun": true}),
        // Stopped while it ran: not a refusal.
        json!({"toolDenialKind": "user-rejected"}),
        json!({"toolDenialKind": "user-rejected", "toolDenialAfterRun": true}),
        json!({"toolDenialKind": "user-rejected", "toolDenialBeforeRun": true,
            "toolDenialUnanswered": "stream-closed"}),
        json!({"toolDenialKind": "user-rejected", "toolDenialBeforeRun": true,
            "toolDenialFromHost": true}),
        // No person at a prompt: `claude -p` and programs built on the SDK.
        json!({"toolDenialKind": "user-rejected", "toolDenialBeforeRun": true,
            "entrypoint": "sdk-cli"}),
        json!({"permissionDecision": {"decision": "accept", "source": "user_temporary"},
            "entrypoint": "sdk-ts"}),
        json!({"toolDenialKind": "user-rejected", "toolDenialBeforeRun": true,
            "entrypoint": "claude-code-github-action"}),
        json!({"toolDenialKind": "user-rejected", "toolDenialBeforeRun": true,
            "entrypoint": null}),
        // A `claude -p` started by a terminal session, and a background session.
        json!({"toolDenialKind": "user-rejected", "toolDenialBeforeRun": true,
            "entrypointInherited": true}),
        json!({"toolDenialKind": "user-rejected", "toolDenialBeforeRun": true,
            "sessionKind": "bg"}),
        // A branched session repeats the original session's lines.
        json!({"permissionDecision": {"decision": "accept", "source": "user_temporary"},
            "forkedFrom": {"sessionId": "original"}}),
    ] {
        assert_eq!(outcome_of(fields.clone()), None, "{fields}");
    }
}

#[test]
fn automatic_and_unproven_decisions_are_only_counted_here() {
    let mut machine = Machine::new();
    machine.turn_ended(&[
        call("m1", "toolu_1"),
        result(
            "toolu_1",
            1,
            json!({"permissionDecision": {"decision": "accept", "source": "config"}}),
        ),
        call("m2", "toolu_2"),
        result(
            "toolu_2",
            2,
            json!({"permissionDecision": {"decision": "accept", "source": "user_permanent"}}),
        ),
    ]);
    assert!(machine.uploads().is_empty());
    assert_eq!(machine.counter("claude-code_decision_automatic"), 1);
    assert_eq!(machine.counter("claude-code_decision_unproven"), 1);
}

#[test]
fn stopping_several_calls_at_once_refuses_none_of_them() {
    let mut machine = Machine::new();
    machine.turn_ended(&[
        call("m1", "toolu_1"),
        call("m1", "toolu_2"),
        result("toolu_1", 1, refused()),
        result("toolu_2", 1, refused()),
        // One was running when the person stopped it; the other never started.
        call("m2", "toolu_3"),
        call("m2", "toolu_4"),
        result("toolu_3", 2, json!({"toolDenialKind": "user-rejected"})),
        result("toolu_4", 2, refused()),
        // Two questions were waiting; the person saw only the first.
        call("m3", "toolu_5"),
        call("m3", "toolu_6"),
        result("toolu_5", 3, stopped_at_the_question()),
        result("toolu_6", 3, stopped_at_the_question()),
    ]);
    assert!(machine.uploads().is_empty());
    assert_eq!(machine.counter("claude-code_decision_unproven"), 6);
}

#[test]
fn an_answered_question_is_not_a_permission() {
    let mut machine = Machine::new();
    let mut question = call("m1", "toolu_1");
    question["message"]["content"][0]["name"] = json!("AskUserQuestion");
    machine.turn_ended(&[question, result("toolu_1", 1, approved_once())]);
    assert!(machine.uploads().is_empty());
}

#[test]
fn each_decision_is_read_once_even_when_the_next_turn_has_started() {
    let mut machine = Machine::new();
    // The next turn's call is already in the file, without its result.
    machine.turn_ended(&[
        call("m1", "toolu_1"),
        result("toolu_1", 1, approved_once()),
        call("m2", "toolu_2"),
    ]);
    assert_eq!(machine.outcomes().len(), 1);
    machine.turn_ended(&[]);
    assert!(machine.uploads().is_empty());

    machine.restart();
    machine.turn_ended(&[result("toolu_2", 2, refused())]);
    let records = machine.uploads();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["tool_call_id"], "toolu_2");
    machine.turn_ended(&[]);
    assert!(machine.uploads().is_empty());
}

#[test]
fn a_long_transcript_is_read_to_its_end() {
    let mut machine = Machine::new();
    let lines = (0..1_500)
        .flat_map(|n| {
            let id = format!("toolu_{n}");
            [call(&format!("m{n}"), &id), result(&id, 1, approved_once())]
        })
        .collect::<Vec<_>>();
    machine.turn_ended(&lines);
    assert_eq!(machine.uploads().len() + machine.uploads().len(), 1_500);
}

#[test]
fn nothing_is_read_or_kept_without_an_active_lease() {
    let mut machine = Machine::new();
    let lines = [
        call("m0", "toolu_0"),
        result("toolu_0", -1, approved_once()),
        call("m1", "toolu_1"),
        result("toolu_1", 1, approved_once()),
    ];
    machine.turn_ended_under(&UNAVAILABLE_LEASE_CONTEXT, &lines);
    assert!(machine.uploads().is_empty());

    // Under a lease, only decisions made while it was active are sent.
    machine.turn_ended(&[]);
    let records = machine.uploads();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["tool_call_id"], "toolu_1");
    assert_eq!(machine.counter("claude-code_decision_outside_lease"), 1);
}

#[test]
fn exact_needs_the_same_call_recorded_here_in_the_last_seven_days() {
    const WEEK: i64 = 7 * 24 * 60;
    for (decided_at, recorded_id, join) in [
        (0, "toolu_1", "exact"),
        (WEEK - 1, "toolu_1", "exact"),
        (-1, "toolu_1", "unavailable"),
        (WEEK + 1, "toolu_1", "unavailable"),
        (0, "toolu_other", "unavailable"),
    ] {
        let mut machine = Machine::new();
        machine.numbat(&[numbat_event("tool.call", "claude-code", recorded_id, 0)]);
        machine.restart();
        machine.turn_ended_under(
            &LongLease,
            &[
                call("m1", "toolu_1"),
                result("toolu_1", decided_at, approved_once()),
            ],
        );
        assert_eq!(
            machine.outcomes(),
            [("approved".to_string(), join.to_string())],
            "decided {decided_at} minutes after the call {recorded_id}"
        );
    }
}

/// Also covers the minute before the test starts.
struct LongLease;

impl SecurityLeaseContext for LongLease {
    fn current(&self) -> Option<LeaseSnapshot> {
        Lease.current().map(|lease| LeaseSnapshot {
            issued_at: start() - Duration::days(1),
            ..lease
        })
    }

    fn lease_at(&self, _: DateTime<Utc>) -> Option<LeaseSnapshot> {
        self.current()
    }

    fn issued(&self, _: &str) -> Option<LeaseSnapshot> {
        self.current()
    }
}

#[test]
fn another_sessions_tool_call_is_not_an_exact_join() {
    let mut machine = Machine::new();
    let mut other = numbat_event("tool.call", "claude-code", "toolu_1", 0);
    other["session_id"] = json!("another-session");
    machine.numbat(&[other]);
    machine.turn_ended(&[call("m1", "toolu_1"), result("toolu_1", 1, approved_once())]);
    assert_eq!(
        machine.outcomes(),
        [("approved".to_string(), "unavailable".to_string())]
    );
}

#[test]
fn recorded_tool_calls_are_deleted_after_seven_days() {
    let mut machine = Machine::new();
    machine.numbat(&[numbat_event("tool.call", "claude-code", "toolu_old", 0)]);
    machine.numbat(&[numbat_event(
        "tool.call",
        "claude-code",
        "toolu_new",
        8 * 24 * 60,
    )]);
    let kept: i64 = git_ai::sqlite::open_with_memory_limits(machine.temp.path().join("queue.db"))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM security_tool_calls", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(kept, 1);
}

#[test]
fn numbats_automatic_claude_decisions_are_not_a_persons() {
    let mut machine = Machine::new();
    machine.numbat(&[
        numbat_event("permission.requested", "claude-code", "toolu_1", 1),
        numbat_event("permission.denied", "claude-code", "toolu_1", 2),
        numbat_event("permission.approved", "claude-code", "toolu_1", 3),
        numbat_event("permission.denied", "hermes", "call_1", 4),
    ]);
    let records = machine.uploads();
    let sent = records
        .iter()
        .map(|record| (record["source_agent"].as_str(), record["outcome"].as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        sent,
        [
            (Some("claude-code"), Some("requested")),
            (Some("hermes"), Some("denied"))
        ]
    );
    assert_eq!(machine.counter("claude-code_decision_automatic"), 2);
}
