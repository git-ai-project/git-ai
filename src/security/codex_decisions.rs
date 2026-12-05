//! A person's answers to Codex's permission prompts.
//!
//! Codex reports no answers. Its `PermissionRequest` hook reports each question
//! with the session ID, the turn ID and the command, and its rollout shows what
//! became of that command in that turn. An answer counts only if those match.
//! The command itself is never stored here, only its hash.

use crate::error::GitAiError;
use crate::metrics::delivery::MetricDeliveryHealthBinding;
use crate::security::activation::SecurityLeaseContext;
use crate::security::delivery_queue::{PermissionRequest, SecurityRecordQueue};
use crate::security::person_decisions::{DecisionBatch, PersonAnswer};
use crate::security::records::{PermissionJoinTracker, record_id};
use crate::streams::types::read_jsonl_from_offset;
use crate::streams::watermark::ByteOffsetWatermark;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const CODEX: &str = "codex";
const LINES_PER_BATCH: usize = 1_000;
/// A rollout is read once Codex stopped writing to it: a stopped command's record
/// is written after the record that the turn was interrupted.
const QUIET_SECS: u64 = 60;

static NOTED_REQUESTS: Mutex<Vec<PermissionRequest>> = Mutex::new(Vec::new());

/// Remembers a question Codex is about to ask, for the next security poll.
pub fn note_request(request: PermissionRequest) {
    if let Ok(mut noted) = NOTED_REQUESTS.lock() {
        noted.push(request);
    }
}

pub fn command_hash(command: &str) -> String {
    record_id("command", &[command.trim()])
}

/// Saves the questions noted since the last poll, if a lease is active, and
/// queues the answers that can be read now.
pub(crate) fn poll_noted_requests(
    queue: &mut SecurityRecordQueue,
    leases: &dyn SecurityLeaseContext,
    binding: Option<&MetricDeliveryHealthBinding>,
    joins: &mut PermissionJoinTracker,
    now: u64,
) -> Result<(), GitAiError> {
    static SIZES_READ: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());
    let noted = NOTED_REQUESTS
        .lock()
        .map(|mut noted| std::mem::take(&mut *noted))
        .unwrap_or_default();
    if leases.current().is_some() {
        queue.record_permission_requests(&noted)?;
    }
    let Ok(mut sizes_read) = SIZES_READ.lock() else {
        return Ok(());
    };
    poll_codex_decisions(queue, leases, binding, joins, &mut sizes_read, now)
}

/// Queues the answers in every rollout that has an open question and is quiet.
pub fn poll_codex_decisions(
    queue: &mut SecurityRecordQueue,
    leases: &dyn SecurityLeaseContext,
    binding: Option<&MetricDeliveryHealthBinding>,
    joins: &mut PermissionJoinTracker,
    sizes_read: &mut BTreeMap<PathBuf, u64>,
    now: u64,
) -> Result<(), GitAiError> {
    let (Some(_), Some(binding)) = (leases.current(), binding) else {
        return Ok(());
    };
    let rollouts = queue.rollouts_with_open_requests(now)?;
    sizes_read.retain(|path, _| rollouts.contains(path));
    for rollout in rollouts {
        let Some(size) = quiet_size(&rollout, now) else {
            continue;
        };
        if sizes_read.get(&rollout) == Some(&size) {
            continue;
        }
        // One unreadable rollout must not stop the others. Its offset is kept.
        if read_rollout(&rollout, queue, leases, binding, joins, now).is_err() {
            tracing::warn!("reading Codex permission decisions failed");
        }
        sizes_read.insert(rollout, size);
    }
    Ok(())
}

/// The file's size, if it hasn't changed for `QUIET_SECS`.
fn quiet_size(path: &Path, now: u64) -> Option<u64> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = DateTime::<Utc>::from(metadata.modified().ok()?).timestamp();
    (now.saturating_sub(modified.max(0) as u64) >= QUIET_SECS).then_some(metadata.len())
}

/// What the rollout says about one turn.
#[derive(Default)]
struct Turn {
    /// Who answers its permission prompts: `user`, or Codex's own reviewer.
    reviewers: Vec<String>,
    runs: Vec<Run>,
    interrupted_at: Option<String>,
    ended: bool,
}

struct Run {
    command_hash: String,
    call_id: String,
    status: String,
    at: String,
}

fn read_rollout(
    path: &Path,
    queue: &mut SecurityRecordQueue,
    leases: &dyn SecurityLeaseContext,
    binding: &MetricDeliveryHealthBinding,
    joins: &mut PermissionJoinTracker,
    now: u64,
) -> Result<(), GitAiError> {
    let transcript = record_id("transcript", &[&path.to_string_lossy()]);
    let mut requests = queue.permission_requests(path)?;
    let mut turns = requests
        .iter()
        .map(|request| (request.turn_id.clone(), Turn::default()))
        .collect::<HashMap<_, _>>();
    // Where to start the next read: the batch in which each turn started.
    let mut turn_starts = HashMap::<String, u64>::new();
    let mut offset = queue.transcript_offset(&transcript)?;
    let mut last_turn_start = offset;
    loop {
        let start = ByteOffsetWatermark::new(offset);
        let batch = read_jsonl_from_offset(path, &start, LINES_PER_BATCH)
            .map_err(|error| GitAiError::Generic(error.to_string()))?;
        for line in &batch.events {
            let Some(payload) = line.get("payload") else {
                continue;
            };
            let Some(turn_id) = text(payload, "turn_id") else {
                continue;
            };
            if text(payload, "type") == Some("task_started") {
                last_turn_start = offset;
            }
            if let Some(turn) = turns.get_mut(turn_id) {
                turn_starts.entry(turn_id.to_string()).or_insert(offset);
                turn.add(line, payload);
            }
        }
        if let Some(next) = batch
            .new_watermark
            .as_any()
            .downcast_ref::<ByteOffsetWatermark>()
        {
            offset = next.0;
        }
        if batch.events.len() < LINES_PER_BATCH {
            break;
        }
    }

    let mut batch = DecisionBatch::default();
    let mut next_start = last_turn_start;
    for index in 0..requests.len() {
        let request = &requests[index];
        if request.outcome.is_some() {
            continue;
        }
        let turn = &turns[&request.turn_id];
        let outcome = turn.outcome(request, &requests);
        match &outcome {
            Outcome::Open => {
                if let Some(start) = turn_starts.get(&request.turn_id) {
                    next_start = next_start.min(*start);
                }
                continue;
            }
            Outcome::Automatic => batch.count(CODEX, "automatic"),
            Outcome::Unproven => batch.count(CODEX, "unproven"),
            Outcome::Approved(Run { call_id, at, .. }) => {
                let id = request.tool_call_id.as_deref().unwrap_or(call_id);
                batch.add(&request.answer(true, Some(id), at), queue, leases, joins)?;
            }
            Outcome::Denied(at) => {
                let id = request.tool_call_id.as_deref();
                batch.add(&request.answer(false, id, at), queue, leases, joins)?;
            }
        }
        let label = outcome.label();
        batch.settled_requests.push((request.row_id, label));
        requests[index].outcome = Some(label.to_string());
    }
    queue.commit_transcript(&transcript, next_start, &batch, binding, now)
}

enum Outcome<'a> {
    Approved(&'a Run),
    /// The time at which the person stopped the turn.
    Denied(&'a str),
    Automatic,
    Unproven,
    /// The turn or the command is still going.
    Open,
}

impl Outcome<'_> {
    fn label(&self) -> &'static str {
        match self {
            Self::Denied(_) => "denied",
            _ => "other",
        }
    }
}

impl PermissionRequest {
    fn answer<'a>(
        &'a self,
        approved: bool,
        tool_call_id: Option<&'a str>,
        timestamp: &'a str,
    ) -> PersonAnswer<'a> {
        PersonAnswer {
            source_agent: CODEX,
            key: format!(
                "{}\0{}",
                self.turn_id,
                self.command_hash.as_deref().unwrap_or_default()
            ),
            approved,
            session_id: &self.session_id,
            tool_call_id,
            tool_name: &self.tool_name,
            timestamp,
        }
    }
}

impl Turn {
    fn add(&mut self, line: &Value, payload: &Value) {
        let at = text(line, "timestamp").unwrap_or_default().to_string();
        if text(line, "type") == Some("turn_context") {
            self.reviewers.push(
                text(payload, "approvals_reviewer")
                    .unwrap_or("unknown")
                    .to_string(),
            );
            return;
        }
        match text(payload, "type") {
            Some("turn_aborted") => {
                self.ended = true;
                if text(payload, "reason") == Some("interrupted") {
                    self.interrupted_at = Some(at);
                }
            }
            Some("task_complete") => self.ended = true,
            Some("item_completed") => {
                let item = &payload["item"];
                if text(item, "type") == Some("CommandExecution")
                    && let Some(command) = item["command"]
                        .as_array()
                        .and_then(|command| command.last()?.as_str())
                    && let (Some(call_id), Some(status)) = (text(item, "id"), text(item, "status"))
                {
                    self.runs.push(Run {
                        command_hash: command_hash(command),
                        call_id: call_id.to_string(),
                        status: status.to_string(),
                        at,
                    });
                }
            }
            _ => {}
        }
    }

    /// The runs of this command that ended after the question.
    fn runs_after(&self, request: &PermissionRequest) -> Vec<&Run> {
        self.runs
            .iter()
            .filter(|run| {
                Some(&run.command_hash) == request.command_hash.as_ref()
                    && run
                        .at
                        .parse::<DateTime<Utc>>()
                        .is_ok_and(|at| at >= request.requested_at)
            })
            .collect()
    }

    fn outcome(&self, request: &PermissionRequest, all: &[PermissionRequest]) -> Outcome<'_> {
        if self.reviewers.is_empty() && !self.ended {
            return Outcome::Open;
        }
        if self
            .reviewers
            .iter()
            .any(|reviewer| reviewer == "auto_review" || reviewer == "guardian_subagent")
        {
            return Outcome::Automatic;
        }
        if self.reviewers.is_empty() || self.reviewers.iter().any(|reviewer| reviewer != "user") {
            return Outcome::Unproven;
        }
        let Some(command_hash) = &request.command_hash else {
            return if self.ended {
                Outcome::Unproven
            } else {
                Outcome::Open
            };
        };
        let same_command =
            |other: &&PermissionRequest| other.command_hash.as_ref() == Some(command_hash);
        let in_turn = || all.iter().filter(|other| other.turn_id == request.turn_id);
        let asked_once = in_turn().filter(same_command).count() == 1;
        // "Yes" for the rest of the session may answer the same command again.
        let may_be_remembered = all.iter().filter(same_command).any(|other| {
            other.row_id < request.row_id && other.outcome.as_deref() != Some("denied")
        });
        // Stopping the turn also drops questions that nobody has seen yet.
        let not_run = in_turn()
            .filter(|other| self.runs_after(other).is_empty())
            .count();
        match (self.runs_after(request).as_slice(), &self.interrupted_at) {
            ([run], _) if asked_once && !may_be_remembered && run.status == "completed" => {
                Outcome::Approved(run)
            }
            // A refusal always ends the turn, so this command ran and failed by itself.
            ([run], None)
                if asked_once && !may_be_remembered && run.status == "failed" && self.ended =>
            {
                Outcome::Approved(run)
            }
            ([], Some(at)) if not_run == 1 => Outcome::Denied(at),
            _ if self.ended => Outcome::Unproven,
            _ => Outcome::Open,
        }
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}
