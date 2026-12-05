//! What the Claude Code and Codex readers share: one person's answer to one
//! permission prompt, as a `permission_event` joined to its tool call.

use crate::error::GitAiError;
use crate::security::activation::SecurityLeaseContext;
use crate::security::delivery_queue::SecurityRecordQueue;
use crate::security::records::{PermissionJoinTracker, ProjectedRecord, project_numbat_record};
use crate::security::shipper::{increment, join_recorded_tool_call};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

const MAX_ID_CHARS: usize = 128;

pub(crate) struct PersonAnswer<'a> {
    pub source_agent: &'a str,
    /// What identifies this answer among the session's answers.
    pub key: String,
    pub approved: bool,
    pub session_id: &'a str,
    pub tool_call_id: Option<&'a str>,
    pub tool_name: &'a str,
    pub timestamp: &'a str,
}

/// What one read of a transcript adds to the queue, saved with its new offset.
#[derive(Debug, Default)]
pub struct DecisionBatch {
    pub records: Vec<ProjectedRecord>,
    pub counters: BTreeMap<String, u64>,
    /// Permission requests that are settled: their row ID and outcome.
    pub settled_requests: Vec<(i64, &'static str)>,
}

impl DecisionBatch {
    pub(crate) fn count(&mut self, agent: &str, what: &str) {
        increment(&mut self.counters, &format!("{agent}_decision_{what}"));
    }

    /// Adds the answer if a lease was active when the person gave it.
    pub(crate) fn add(
        &mut self,
        answer: &PersonAnswer,
        queue: &SecurityRecordQueue,
        leases: &dyn SecurityLeaseContext,
        joins: &mut PermissionJoinTracker,
    ) -> Result<(), GitAiError> {
        let agent = answer.source_agent;
        if !answer.is_valid() {
            self.count(agent, "unproven");
            return Ok(());
        }
        let lease = answer
            .timestamp
            .parse()
            .ok()
            .and_then(|at| leases.lease_at(at));
        let Some(lease) = lease else {
            self.count(agent, "outside_lease");
            return Ok(());
        };
        if let Some(mut record) = project_numbat_record(
            answer.as_numbat_event().to_string().as_bytes(),
            &lease,
            &HashMap::new(),
            joins,
            false,
        ) {
            join_recorded_tool_call(&mut record, queue)?;
            let text = |key: &str| record.json[key].as_str().unwrap_or_default();
            self.count(agent, &format!("{}_{}", text("outcome"), text("join")));
            self.records.push(record);
        }
        Ok(())
    }
}

impl PersonAnswer<'_> {
    /// The upload contract's limits for IDs, names and times.
    fn is_valid(&self) -> bool {
        let is_id = |id: &str| {
            (1..=MAX_ID_CHARS).contains(&id.chars().count()) && !id.contains(char::is_whitespace)
        };
        is_id(self.session_id)
            && self.tool_call_id.is_none_or(is_id)
            && is_id(self.tool_name)
            && self.timestamp.ends_with('Z')
    }

    fn as_numbat_event(&self) -> Value {
        let mut event = json!({
            "schema_version": "0.5.0",
            "record_type": "event",
            "event_id": format!("{}\0{}\0{}", self.source_agent, self.session_id, self.key),
            "event_type": if self.approved { "permission.approved" } else { "permission.denied" },
            "source_agent": self.source_agent,
            "timestamp": self.timestamp,
            "session_id": self.session_id,
            "tool_name": self.tool_name,
        });
        if let Some(tool_call_id) = self.tool_call_id {
            event["tool_call_id"] = Value::from(tool_call_id);
        }
        event
    }
}
